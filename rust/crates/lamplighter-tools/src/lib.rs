// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/robinhood/cmd_helpers.c and .h
// (parse_status_arg, check_status_args, class_format, status_format,
// cb_redirect_all), src/common/rbh_misc.c (SearchConfig, Path2Id,
// mode_string) and src/list_mgr/listmgr_common.c (lmgr_err2str)
// (Copyright (C) CEA/DAM, CeCILL-C).
//
// This software is governed by the CeCILL-C license under French law and
// abiding by the rules of distribution of free software (see LICENSE).

//! What Lamplighter's command-line tools share, in Rust: finding the
//! configuration file, option parsing through glibc's getopt (so options
//! and their error messages are C's), status arguments, the filesystem
//! path of an argument, and output helpers.

use std::ffi::{CStr, CString};
use std::io::Write;
use std::os::raw::{c_char, c_int};
use std::os::unix::ffi::OsStrExt;

use lamplighter_config::cat;
use lamplighter_config::logs::{self, LogState, LVL_CRIT};
use lamplighter_config::policies::Policies;
use lamplighter_config::smi::Registry;
use lamplighter_listmgr::fsinfo::{EntryId, FsInfo};

/// Standard output, buffered as C's stdio buffers it: the one buffer a
/// log on stdout shares (lamplighter_config::logs::stdout_write), so their
/// lines come out in C's order. Flushed at exit.
pub struct Out(());

impl Out {
    pub fn new() -> Out {
        Out(())
    }
    pub fn write(&mut self, b: &[u8]) {
        lamplighter_config::logs::stdout_write(b);
    }
    pub fn flush(&mut self) {
        lamplighter_config::logs::stdout_flush();
    }
}

impl Default for Out {
    fn default() -> Self {
        Out::new()
    }
}

/// Write to standard error (unbuffered, as C's stderr).
pub fn eprint(b: &[u8]) {
    let _ = std::io::stderr().write_all(b);
}

/// The program name: the base name of argv[0].
pub fn bin_name() -> String {
    let argv0 = std::env::args_os().next().map(|a| a.as_bytes().to_vec()).unwrap_or_default();
    String::from_utf8_lossy(argv0.rsplit(|&c| c == b'/').next().unwrap_or(b"")).into_owned()
}

pub fn strerror(e: i32) -> String {
    // SAFETY: strerror returns a valid C string.
    unsafe { CStr::from_ptr(libc::strerror(e)).to_string_lossy().into_owned() }
}

fn access(p: &[u8]) -> bool {
    let Ok(c) = CString::new(p) else { return false };
    // SAFETY: a valid C string.
    unsafe { libc::access(c.as_ptr(), libc::F_OK) == 0 }
}

fn fnmatch(pat: &str, s: &[u8]) -> bool {
    let p = CString::new(pat).expect("no NUL");
    let Ok(v) = CString::new(s) else { return false };
    // SAFETY: two valid C strings.
    unsafe { libc::fnmatch(p.as_ptr(), v.as_ptr(), 0) == 0 }
}

/// SearchConfig: the configuration file to use, and whether it differs
/// from the argument. Err(unmatched) when none (or several) match.
pub fn search_config(cfg_in: &[u8]) -> Result<(Vec<u8>, bool), Vec<u8>> {
    let dir = format!("{}/lamplighter.d", lamplighter_common::build::SYSCONFDIR);
    let env = std::env::var_os("LAMPLIGHTER_CFG_DEFAULT").map(|v| v.as_bytes().to_vec());
    let cfg: Option<Vec<u8>> = if cfg_in.is_empty() { env } else { Some(cfg_in.to_vec()) };
    let unmatched = match &cfg {
        Some(c) => lamplighter_config::cstr(c)[..c.len().min(1023)].to_vec(),
        None => format!("{dir}/*.conf").into_bytes(),
    };
    match cfg.filter(|c| !c.is_empty()) {
        None => {
            let mut found = 0;
            let mut out = Vec::new();
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for e in rd.flatten() {
                    let name = e.file_name();
                    let n = name.as_bytes();
                    if n.first() == Some(&b'.') || (!fnmatch("*.conf", n) && !fnmatch("*.cfg", n)) {
                        continue;
                    }
                    out = cat!(dir, b"/", n);
                    if access(&out) {
                        found += 1;
                        if found >= 2 {
                            break;
                        }
                    }
                }
            }
            if found == 1 { Ok((out, true)) } else { Err(unmatched) }
        }
        Some(c) => {
            if access(&c) {
                return Ok((c[..c.len().min(1023)].to_vec(), false));
            }
            if c.contains(&b'/') {
                return Err(unmatched);
            }
            let has_ext = c.contains(&b'.');
            let cp = &c[..c.len().min(1023)];
            if has_ext {
                let p = cat!(dir, b"/", cp);
                if access(&p) {
                    return Ok((p, true));
                }
            }
            for ext in [".conf", ".cfg"] {
                let p = cat!(dir, b"/", cp, ext);
                if access(&p) {
                    return Ok((p, true));
                }
            }
            Err(unmatched)
        }
    }
}

/// lmgr_err2str
pub fn lmgr_err2str(rc: i32) -> &'static str {
    match rc {
        0 => "success",
        2 => "entry doesn't exist",
        3 => "entry already exists",
        4 => "end of list",
        5 => "obsolete info",
        6 => "connection failure",
        7 => "request error",
        8 => "buffer is too small",
        9 => "out of memory",
        10 => "missing attribute",
        11 => "operation not supported",
        12 => "invalid argument",
        13 => "read-only attribute",
        14 => "operation not allowed",
        15 => "trigger doesn't exist",
        16 => "deadlock or timeout",
        17 => "invalid DB schema",
        18 => "schema needs to be altered",
        19 => "robinhood signal shutdown",
        _ => "unknown error",
    }
}

/// sscanf(s, SFID)
pub fn scan_sfid(s: &[u8]) -> Option<EntryId> {
    EntryId::scan_sfid(s)
}

pub fn lstat(p: &[u8]) -> Option<libc::stat> {
    let c = CString::new(lamplighter_config::cstr(p)).ok()?;
    // SAFETY: a valid path and buffer.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        (libc::lstat(c.as_ptr(), &mut st) == 0).then_some(st)
    }
}

/// Path2Id: the id of a path, which must be under the filesystem's mount
/// point.
pub fn path2id(log: &LogState, fs: &FsInfo, path: &[u8]) -> Result<EntryId, i32> {
    let c = CString::new(lamplighter_config::cstr(path)).map_err(|_| -libc::EINVAL)?;
    // SAFETY: realpath(path, NULL) allocates the result, freed below.
    let rpath = unsafe {
        let r = libc::realpath(c.as_ptr(), std::ptr::null_mut());
        if r.is_null() {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            logs::display(log, LVL_CRIT, "Path2Id", &cat!(b"Error in realpath(", path, b"): ", strerror(e)));
            return Err(-e);
        }
        let v = CStr::from_ptr(r).to_bytes().to_vec();
        libc::free(r as *mut libc::c_void);
        v
    };
    if rpath.len() >= 4096 {
        logs::display(log, LVL_CRIT, "Path2Id", b"Path length is too long!");
        return Err(-libc::ENAMETOOLONG);
    }
    let mnt = &fs.mount_point;
    if !rpath.starts_with(mnt) {
        let mnts: &[u8] = if mnt.is_empty() { b"(null)" } else { mnt };
        if rpath.as_slice() != lamplighter_config::cstr(path) {
            logs::display(log, LVL_CRIT, "Path2Id", &cat!(b"Error: ", path, b" (", rpath,
                b") is not under filesystem root ", mnts));
        } else {
            logs::display(log, LVL_CRIT, "Path2Id", &cat!(b"Error: ", path, b" is not under filesystem root ", mnts));
        }
        return Err(-libc::EINVAL);
    }
    fs.path2id(log, path)
}

/// parse_status_arg: "<status_name>[:<status_value>]" (a trailing
/// "_status" is removed from the name). The value is None with no ':'.
pub fn parse_status_arg(option: &str, arg: Option<&[u8]>, mandatory_value: bool)
    -> Result<(Vec<u8>, Option<Vec<u8>>), i32> {
    let expect = if mandatory_value { ":<status_value>" } else { "[:<status_value>]" };
    let Some(arg) = arg else {
        eprint(format!("Missing mandatory argument <status_name>{expect} for {option}\n").as_bytes());
        return Err(libc::EINVAL);
    };
    let colon = arg.iter().position(|&c| c == b':');
    if colon.is_none() && mandatory_value {
        eprint(format!("Invalid argument for {option}: <status_name>:<status_value> expected\n").as_bytes());
        return Err(libc::EINVAL);
    }
    let (mut name, value) = match colon {
        Some(c) => (arg[..c].to_vec(), Some(arg[c + 1..].to_vec())),
        None => (arg.to_vec(), None),
    };
    if name.is_empty() {
        eprint(format!("Invalid argument for {option}: <status_name>{expect} expected\n").as_bytes());
        return Err(libc::EINVAL);
    }
    if name.len() > 7 && name.ends_with(b"_status") {
        name.truncate(name.len() - 7);
    }
    Ok((name, value))
}

/// check_status_args: the status manager instance a status or policy
/// name designates, and the value as the status manager spells it (None
/// with no value, Some("") for an empty one). Errors are printed.
pub fn check_status_args(reg: &Registry, policies: Option<&Policies>, name: &[u8], value: Option<&[u8]>)
    -> Result<(u32, Option<Vec<u8>>), i32> {
    let smi = match reg.by_name(name) {
        Some(s) => s.smi_index,
        None => {
            let found = policies.and_then(|p| p.policy_list.iter().find(|p| lamplighter_config::cvt::eq_nocase(&p.name, name)));
            match found {
                Some(p) => match p.status_mgr {
                    Some(s) => s,
                    None => {
                        eprint(&cat!(b"ERROR: policy '", name, b"' doesn't manage status\n"));
                        return Err(-libc::ENOENT);
                    }
                },
                None => {
                    eprint(&cat!(b"ERROR: status manager or policy '", name, b"' is not defined\n"));
                    return Err(-libc::EINVAL);
                }
            }
        }
    };
    let mut out = value.map(|v| v.to_vec());
    if let Some(v) = value.filter(|v| !v.is_empty()) {
        let sm = reg.smi(smi).sm;
        match sm.status(v) {
            Some(s) => out = Some(s.as_bytes().to_vec()),
            None => {
                let allowed = sm.allowed();
                eprint(&cat!(b"ERROR: unexpected value for ", name, b"_status: '", v, b"'. Expected values are: ",
                    &allowed[..allowed.len().min(1023)], b"\n"));
                return Err(-libc::EINVAL);
            }
        }
    }
    Ok((smi, out))
}

/// class_format
pub fn class_format(class: Option<&[u8]>) -> &[u8] {
    match class {
        None => b"[n/a]",
        Some(c) if c.is_empty() => b"[none]",
        Some(c) => c,
    }
}

/// status_format
pub fn status_format(status: Option<&[u8]>) -> &[u8] {
    status.unwrap_or(b"[none]")
}

/// mode_string: the 9 permission characters of `ls -l`
pub fn mode_string(mode: u32) -> [u8; 9] {
    const SBIT: [u32; 9] = [0, 0, libc::S_ISUID, 0, 0, libc::S_ISGID, 0, 0, libc::S_ISVTX];
    const MBIT: [u32; 9] = [libc::S_IRUSR, libc::S_IWUSR, libc::S_IXUSR, libc::S_IRGRP, libc::S_IWGRP, libc::S_IXGRP,
                            libc::S_IROTH, libc::S_IWOTH, libc::S_IXOTH];
    const MODE1: &[u8; 9] = b"rwxrwxrwx";
    const MODE0: &[u8; 9] = b"---------";
    const SMODE1: &[u8; 9] = b"..s..s..t";
    const SMODE0: &[u8; 9] = b"..S..S..T";
    let mut out = [0u8; 9];
    for i in 0..9 {
        out[i] = if mode & SBIT[i] != 0 {
            if mode & MBIT[i] != 0 { SMODE1[i] } else { SMODE0[i] }
        } else if mode & MBIT[i] != 0 {
            MODE1[i]
        } else {
            MODE0[i]
        };
    }
    out
}

/// A string left-aligned (`%-Ns`) or right-aligned (`%Ns`) in N bytes,
/// as C's printf pads.
pub fn pad(s: &[u8], width: usize, left: bool) -> Vec<u8> {
    if s.len() >= width {
        return s.to_vec();
    }
    let fill = vec![b' '; width - s.len()];
    if left { cat!(s, fill) } else { cat!(fill, s) }
}

#[repr(C)]
struct LongOpt {
    name: *const c_char,
    has_arg: c_int,
    flag: *mut c_int,
    val: c_int,
}

extern "C" {
    fn getopt_long(argc: c_int, argv: *const *mut c_char, optstring: *const c_char, longopts: *const LongOpt,
                   longindex: *mut c_int) -> c_int;
    fn getopt_long_only(argc: c_int, argv: *const *mut c_char, optstring: *const c_char, longopts: *const LongOpt,
                        longindex: *mut c_int) -> c_int;
    static mut optarg: *mut c_char;
    static mut optind: c_int;
}

/// no_argument, required_argument, optional_argument
pub const NO_ARG: i32 = 0;
pub const REQ_ARG: i32 = 1;
pub const OPT_ARG: i32 = 2;

/// Command-line parsing with glibc's getopt_long (or getopt_long_only),
/// which also prints the error messages.
pub struct Getopt {
    _cargs: Vec<CString>,
    argv: Vec<*mut c_char>,
    _names: Vec<CString>,
    longopts: Vec<LongOpt>,
    short: CString,
    only: bool,
}

impl Getopt {
    /// `long`: (name, NO_ARG/REQ_ARG/OPT_ARG, value returned)
    pub fn new(short: &str, long: &[(&str, i32, i32)], only: bool) -> Getopt {
        let cargs: Vec<CString> = std::env::args_os().map(|a| CString::new(a.as_bytes()).unwrap_or_default()).collect();
        let mut argv: Vec<*mut c_char> = cargs.iter().map(|c| c.as_ptr() as *mut c_char).collect();
        argv.push(std::ptr::null_mut());
        let names: Vec<CString> = long.iter().map(|l| CString::new(l.0).expect("no NUL")).collect();
        let mut longopts: Vec<LongOpt> = long.iter().zip(&names)
            .map(|(l, n)| LongOpt { name: n.as_ptr(), has_arg: l.1, flag: std::ptr::null_mut(), val: l.2 })
            .collect();
        longopts.push(LongOpt { name: std::ptr::null(), has_arg: 0, flag: std::ptr::null_mut(), val: 0 });
        Getopt { _cargs: cargs, argv, _names: names, longopts, short: CString::new(short).expect("no NUL"), only }
    }

    /// The next option and its argument (None: no argument); None at the
    /// end of the options.
    pub fn next(&mut self) -> Option<(i32, Option<Vec<u8>>)> {
        let mut idx: c_int = 0;
        let argc = (self.argv.len() - 1) as c_int;
        // SAFETY: argv is NULL-terminated and outlives the parsing (getopt
        // permutes it in place); the option table ends with a zero entry.
        let c = unsafe {
            if self.only {
                getopt_long_only(argc, self.argv.as_ptr(), self.short.as_ptr(), self.longopts.as_ptr(), &mut idx)
            } else {
                getopt_long(argc, self.argv.as_ptr(), self.short.as_ptr(), self.longopts.as_ptr(), &mut idx)
            }
        };
        if c == -1 {
            return None;
        }
        // SAFETY: getopt sets optarg for options with an argument.
        let arg = unsafe { (!optarg.is_null()).then(|| CStr::from_ptr(optarg).to_bytes().to_vec()) };
        Some((c, arg))
    }

    /// The arguments after the options (argv + optind).
    pub fn rest(&self) -> Vec<Vec<u8>> {
        // SAFETY: getopt is done; optind indexes the permuted argv.
        let first = unsafe { optind } as usize;
        self.argv[first.min(self.argv.len() - 1)..self.argv.len() - 1].iter()
            // SAFETY: entries of argv are the C strings above.
            .map(|&p| unsafe { CStr::from_ptr(p) }.to_bytes().to_vec())
            .collect()
    }
}

/// A line read from a command's output, up to a NUL byte, without its
/// newline (if it has one)
pub fn chomp(line: &[u8]) -> &[u8] {
    let l = &line[..line.iter().position(|&c| c == 0).unwrap_or(line.len())];
    l.strip_suffix(b"\n").unwrap_or(l)
}

/// cb_redirect_all, for a line read from a command's output: the line,
/// ending in one newline. (C cuts the last byte whatever it is: a last
/// line with no newline lost its last character. Fixed.)
pub fn redirect_line(line: &[u8]) -> Vec<u8> {
    let mut l = chomp(line).to_vec();
    l.push(b'\n');
    l
}

pub mod exec;
pub mod display;

/// lmgr_range2list: "2" or "3,5-8,10-12" (unsigned integers)
pub fn range2list(set: &[u8]) -> Option<Vec<u32>> {
    let set = &set[..set.len().min(1023)];
    let mut out = Vec::new();
    for tok in set.split(|&c| c == b',').filter(|t| !t.is_empty()) {
        let str2int = lamplighter_config::cvt::str2int;
        match tok.iter().position(|&c| c == b'-') {
            None => {
                let v = str2int(tok);
                if v == -1 {
                    return None;
                }
                out.push(v as u32);
            }
            Some(d) => {
                let (a, b) = (str2int(&tok[..d]), str2int(&tok[d + 1..]));
                if a == -1 || b == -1 || b < a {
                    return None;
                }
                out.extend((a as u32)..=(b as u32));
            }
        }
    }
    Some(out)
}

