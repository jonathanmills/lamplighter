// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/robinhood/rbh_report.c (rbh-report)
// (Copyright (C) CEA/DAM, CeCILL-C).
//
// This software is governed by the CeCILL-C license under French law and
// abiding by the rules of distribution of free software (see LICENSE).

//! `lux-report` (formerly `lamplighter-report`): reports on the filesystem from Lamplighter's
//! database. A translation of the C tool (stage 4 of doc/RUST-PLAN.md):
//! the same options (glibc's getopt_long), output, messages, SQL and exit
//! codes.

mod help;
mod reports;

use lamplighter_config::attrs::*;
use lamplighter_config::cat;
use lamplighter_config::load::{load_with, LoadOptions, ALWAYS};
use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_DEBUG, LVL_MAJOR};
use lamplighter_config::modules::{str2debuglevel, GlobalConfig};
use lamplighter_config::policies::Policies;
use lamplighter_listmgr::filter::{Cmp, FValue, Filter};
use lamplighter_listmgr::fsinfo::FsInfo;
use lamplighter_listmgr::lmgr::{check_last_fs, Lmgr};
use lamplighter_listmgr::report::{sz_min_by_index, Profile, Sort, SZ_PROFIL_COUNT};
use lamplighter_listmgr::schema::Schema;
use lamplighter_tools::display::Display;
use lamplighter_tools::{self as tools, class_format, eprint, lmgr_err2str, strerror, Getopt, Out, NO_ARG, OPT_ARG, REQ_ARG};

pub(crate) const REPORT_TAG: &str = "Report";
const DEFAULT_TOP_SIZE: i32 = 20;

const OPT_DUMP_USER: i32 = 256;
const OPT_DUMP_GROUP: i32 = 257;
const OPT_DUMP_OST: i32 = 258;
const OPT_DUMP_STATUS: i32 = 259;
const OPT_CLASS_INFO: i32 = 260;
const OPT_STATUS_INFO: i32 = 261;
const OPT_PROJECT_INFO: i32 = 262;
const SET_NEXT_MAINT: i32 = 300;
const CLEAR_NEXT_MAINT: i32 = 301;
const OPT_BY_COUNT: i32 = 310;
const OPT_BY_AVGSIZE: i32 = 311;
const OPT_COUNT_MIN: i32 = 312;
const OPT_SIZE_PROFILE: i32 = 330;
const OPT_BY_SZ_RATIO: i32 = 331;

// option flags
pub(crate) const CSV: u32 = 0x0001;
pub(crate) const NOHEADER: u32 = 0x0002;
pub(crate) const GROUP: u32 = 0x0004;
pub(crate) const NO_ACCT: u32 = 0x0010;
pub(crate) const SPLITUSERGROUP: u32 = 0x0020;
pub(crate) const BY_COUNT: u32 = 0x0040;
pub(crate) const BY_AVGSIZE: u32 = 0x0080;
pub(crate) const REVERSE: u32 = 0x0100;
pub(crate) const SPROF: u32 = 0x0200;
pub(crate) const BY_SZRATIO: u32 = 0x0400;
pub(crate) const SPLITUSERPROJ: u32 = 0x1000;

/// _LUSTRE
pub(crate) const LUSTRE: bool = lamplighter_listmgr::LUSTRE;

/// str2size: bytes, with an optional unit; None for an invalid size
pub(crate) fn str2size(s: &[u8]) -> Option<u64> {
    let c = std::ffi::CString::new(lamplighter_config::cstr(s)).ok()?;
    let mut v: u64 = 0;
    let mut suffix = vec![0u8; s.len() + 1];
    // SAFETY: the suffix buffer is longer than the input.
    let n = unsafe {
        libc::sscanf(c.as_ptr(), b"%llu%s\0".as_ptr() as *const libc::c_char, &mut v as *mut u64,
                     suffix.as_mut_ptr() as *mut libc::c_char)
    };
    if n <= 0 {
        return None;
    }
    let suffix = lamplighter_config::cstr(&suffix);
    if n == 1 || suffix.is_empty() {
        return Some(v);
    }
    let eq = |a: &str| lamplighter_config::cvt::eq_nocase(suffix, a.as_bytes());
    let k: u64 = 1024;
    let m = if eq("B") {
        1
    } else if eq("kB") || eq("K") {
        k
    } else if eq("MB") || eq("M") {
        k * k
    } else if eq("GB") || eq("G") {
        k * k * k
    } else if eq("TB") || eq("T") {
        k * k * k * k
    } else if eq("PB") || eq("P") {
        k * k * k * k * k
    } else if eq("EB") || eq("E") {
        k * k * k * k * k * k
    } else {
        return None;
    };
    Some(m.wrapping_mul(v))
}

/// szrange_val2index
fn szrange_val2index(val: u64, exact: bool) -> i32 {
    if exact {
        return (0..SZ_PROFIL_COUNT).find(|&i| val == sz_min_by_index(i)).map_or(-1, |i| i as i32);
    }
    let mut i = 0;
    while val > sz_min_by_index(i) {
        if i < SZ_PROFIL_COUNT - 1 {
            if val < sz_min_by_index(i + 1) {
                return i as i32;
            }
        } else {
            return SZ_PROFIL_COUNT as i32 - 1;
        }
        i += 1;
    }
    -1
}

const EXPECTED_SZ_RANGES: &str = "0, 1, 32, 1K, 32K, 1M, 32M, 1G, 32G, 1T";

/// parse_size_range
fn parse_size_range(s: &[u8], p: &mut Profile) -> Result<(), ()> {
    let err = |m: Vec<u8>| {
        eprint(&m);
        Err(())
    };
    let (beg, end): (&[u8], Option<Vec<u8>>) = if let Some(t) = s.iter().position(|&c| c == b'~') {
        (&s[..t], Some(s[t + 1..].to_vec()))
    } else if let Some(t) = s.windows(2).position(|w| w == b"..") {
        (&s[..t], Some(s[t + 2..].to_vec()))
    } else {
        (s, None)
    };
    let Some(sz1) = str2size(beg) else {
        return err(cat!(b"Invalid argument: '", beg, b"' is not a valid size format\n"));
    };
    if end.as_deref().map_or(true, |e| e == b"0") {
        if sz1 != 0 {
            return err(cat!(b"Only 0 is allowed for single value range (", beg, b" not allowed)\n"));
        }
        p.range_ratio_start = 0;
        p.range_ratio_len = 1;
        return Ok(());
    }
    let mut end = end.expect("checked");
    let start = szrange_val2index(sz1, true);
    if start == -1 {
        return err(cat!(b"Invalid argument: ", beg, format!(" is not a valid range start. Allowed values: {EXPECTED_SZ_RANGES}\n")));
    }
    p.range_ratio_start = start as u32;
    if end.is_empty() || lamplighter_config::cvt::eq_nocase(&end, b"inf") {
        p.range_ratio_len = SZ_PROFIL_COUNT as u32 - p.range_ratio_start;
        return Ok(());
    }
    if end.last() == Some(&b'-') {
        end.pop();
        let Some(sz2) = str2size(&end) else {
            return err(cat!(b"Invalid argument: '", end, b"' is not a valid size format\n"));
        };
        let end_idx = szrange_val2index(sz2, true);
        if end_idx <= 0 {
            return err(cat!(b"Invalid argument: ", end, format!(" is not a valid range end. Allowed values: {EXPECTED_SZ_RANGES}\n")));
        }
        if p.range_ratio_start as i32 >= end_idx {
            return err(b"Error: range end < range start\n".to_vec());
        }
        p.range_ratio_len = end_idx as u32 - p.range_ratio_start;
        Ok(())
    } else {
        let Some(sz2) = str2size(&end) else {
            return err(cat!(b"Invalid argument: '", end, b"' is not a valid size format\n"));
        };
        let end_idx = szrange_val2index(sz2, false);
        if end_idx < 0 {
            return err(cat!(b"Invalid argument: ", end, b" is not a valid range end: terminate it with '-'\n"));
        }
        if p.range_ratio_start as i32 > end_idx {
            return err(b"Error: range end < range start\n".to_vec());
        }
        p.range_ratio_len = end_idx as u32 - p.range_ratio_start + 1;
        Ok(())
    }
}

/// The program's state once the configuration and the database are set.
pub(crate) struct Rep<'r> {
    pub lmgr: Lmgr,
    pub schema: Schema<'r>,
    pub log: LogState,
    pub g: GlobalConfig,
    pub fs: FsInfo,
    pub policies: Option<&'r Policies>,
    pub numbers: bool,
    pub path_filter: Vec<u8>,
    pub class_filter: Vec<u8>,
    pub projid: i32,
    pub count_min: u32,
    pub size_profile: Profile,
    pub fs_ok: bool,
    /// TryId2path's state: None before its first call
    pub resolvable: Option<bool>,
}

impl Rep<'_> {
    pub fn display(&self, level: i32, msg: &[u8]) {
        logs::display(&self.log, level, REPORT_TAG, msg);
    }

    pub fn disp(&self) -> Display<'_> {
        Display { reg: self.schema.reg, numbers: self.numbers }
    }

    pub fn profile(&self, flags: u32) -> Option<Profile> {
        (flags & SPROF != 0).then_some(self.size_profile)
    }

    /// append_path_filter
    fn append_path_filter(&mut self, f: &mut Filter) -> Result<(), i32> {
        if self.path_filter.last() == Some(&b'/') {
            self.path_filter.pop();
        }
        let pf = self.path_filter.clone();
        let root = self.g.fs_path.clone();
        if pf == root {
            return Ok(());
        }
        if pf.len() < root.len() {
            if root.starts_with(&pf) && root[pf.len()] == b'/' {
                eprint(&cat!(b"WARNING: '", pf, b"' is a top level directory of '", root, b"'. Filter ignored.\n"));
                return Ok(());
            }
            eprint(&cat!(b"ERROR: '", pf, b"' is not under filesystem root '", root, b"'.\n"));
            return Err(-libc::EINVAL);
        }
        // escape the POSIX ERE characters that mean nothing in a glob,
        // then translate the glob ones (the root is not escaped)
        let mut tmp = Vec::new();
        for &c in &pf[root.len()..] {
            if b".^$+(){}\\|".contains(&c) {
                tmp.push(b'\\');
            }
            tmp.push(c);
        }
        let mut t2 = Vec::new();
        for &c in &tmp {
            match c {
                b'*' => t2.extend_from_slice(b".*"),
                b'?' => t2.push(b'.'),
                c => t2.push(c),
            }
        }
        let re = cat!(root, t2, b"($|/.*)");
        let log = self.log.clone();
        f.add(&log, ATTR_INDEX_FULLPATH, Cmp::Rlike, FValue::Str(Some(re)), 0)
    }

    /// mk_global_filters: the -P, -C and -p filters (into `f`, created
    /// when needed)
    pub fn mk_global_filters(&mut self, out: &mut Out, f: &mut Option<Filter>, do_display: bool) -> Result<(), i32> {
        let log = self.log.clone();
        if !self.path_filter.is_empty() {
            if do_display {
                out.write(&cat!(b"filter path: ", self.path_filter, b"\n"));
            }
            let mut flt = f.take().unwrap_or_default();
            let r = self.append_path_filter(&mut flt);
            *f = Some(flt);
            r?;
        }
        if !self.class_filter.is_empty() {
            if do_display {
                out.write(&cat!(b"filter class: ", class_format(Some(&self.class_filter)), b"\n"));
            }
            let mut flt = f.take().unwrap_or_default();
            let r = flt.add(&log, ATTR_INDEX_FILECLASS, Cmp::Like, FValue::Str(Some(self.class_filter.clone())), 0);
            *f = Some(flt);
            r?;
        }
        if self.projid != -1 {
            if do_display {
                out.write(format!("filter projid: {}\n", self.projid as u32).as_bytes());
            }
            let mut flt = f.take().unwrap_or_default();
            let r = flt.add(&log, ATTR_INDEX_PROJID, Cmp::Equal, FValue::Int(self.projid as u32 as i64), 0);
            *f = Some(flt);
            r?;
        }
        Ok(())
    }
}

fn main() {
    let bin = tools::bin_name();
    let mut out = Out::new();
    let code = run(&bin, &mut out);
    out.flush();
    std::process::exit(code);
}

/// The C main(), returning its exit status.
fn run(bin: &str, out: &mut Out) -> i32 {
    let mut long: Vec<(&str, i32, i32)> = vec![
        ("activity", NO_ARG, b'a' as i32), ("fsinfo", NO_ARG, b'i' as i32), ("fs-info", NO_ARG, b'i' as i32),
        ("entry-info", REQ_ARG, b'e' as i32), ("entryinfo", REQ_ARG, b'e' as i32),
        ("userinfo", OPT_ARG, b'u' as i32), ("user-info", OPT_ARG, b'u' as i32),
        ("groupinfo", OPT_ARG, b'g' as i32), ("group-info", OPT_ARG, b'g' as i32),
        ("classinfo", OPT_ARG, OPT_CLASS_INFO), ("class-info", OPT_ARG, OPT_CLASS_INFO),
        ("statusinfo", REQ_ARG, OPT_STATUS_INFO), ("status-info", REQ_ARG, OPT_STATUS_INFO),
        ("projectinfo", OPT_ARG, OPT_PROJECT_INFO), ("project-info", OPT_ARG, OPT_PROJECT_INFO),
        ("topdirs", OPT_ARG, b'd' as i32), ("top-dirs", OPT_ARG, b'd' as i32),
        ("topsize", OPT_ARG, b's' as i32), ("top-size", OPT_ARG, b's' as i32),
        ("topusers", OPT_ARG, b'U' as i32), ("top-users", OPT_ARG, b'U' as i32),
        ("oldest-files", OPT_ARG, b'o' as i32), ("oldest-empty-dirs", OPT_ARG, b'O' as i32),
        ("deferred-rm", NO_ARG, b'R' as i32), ("dump", NO_ARG, b'D' as i32), ("dump-all", NO_ARG, b'D' as i32),
        ("dump-user", REQ_ARG, OPT_DUMP_USER), ("dump-group", REQ_ARG, OPT_DUMP_GROUP)];
    if LUSTRE {
        long.push(("dump-ost", REQ_ARG, OPT_DUMP_OST));
    }
    long.extend([
        ("dump-status", REQ_ARG, OPT_DUMP_STATUS), ("szprof", NO_ARG, OPT_SIZE_PROFILE),
        ("size-profile", NO_ARG, OPT_SIZE_PROFILE), ("filter-path", REQ_ARG, b'P' as i32),
        ("filter-class", REQ_ARG, b'C' as i32), ("filter-project", REQ_ARG, b'p' as i32),
        ("split-user-groups", NO_ARG, b'S' as i32), ("split-user-projects", NO_ARG, b'J' as i32),
        ("by-count", NO_ARG, OPT_BY_COUNT), ("by-avgsize", NO_ARG, OPT_BY_AVGSIZE), ("by-avg-size", NO_ARG, OPT_BY_AVGSIZE),
        ("by-szratio", REQ_ARG, OPT_BY_SZ_RATIO), ("by-size-ratio", REQ_ARG, OPT_BY_SZ_RATIO),
        ("count-min", REQ_ARG, OPT_COUNT_MIN), ("reverse", NO_ARG, b'r' as i32),
        ("next-maintenance", OPT_ARG, SET_NEXT_MAINT), ("cancel-maintenance", NO_ARG, CLEAR_NEXT_MAINT),
        ("config-file", REQ_ARG, b'f' as i32), ("csv", NO_ARG, b'c' as i32), ("no-header", NO_ARG, b'q' as i32),
        ("log-level", REQ_ARG, b'l' as i32), ("help", NO_ARG, b'h' as i32), ("version", NO_ARG, b'V' as i32),
        ("force-no-acct", NO_ARG, b'F' as i32)]);
    let help_tail = if LUSTRE { help::HELP_TAIL_LUSTRE } else { help::HELP_TAIL };
    let mut getopt = Getopt::new("aiDe:u:g:d:s:rU:P:C:Rf:cql:hVFSJo:O:p:", &long, false);

    let mut config: Vec<u8> = Vec::new();
    let mut forced: Option<i32> = None;
    let (mut activity, mut fs_info, mut entry_info) = (false, false, None::<Vec<u8>>);
    let (mut user_info, mut user_name) = (false, Vec::new());
    let (mut group_info, mut group_name) = (false, Vec::new());
    let (mut project_info, mut class_info) = (false, false);
    let (mut topdirs, mut topsize, mut old_files, mut old_dirs, mut topuser) = (0i32, 0i32, 0i32, 0i32, 0i32);
    let mut deferred_rm = false;
    let mut dump_all = false;
    let mut dump_user: Option<Vec<u8>> = None;
    let mut dump_group: Option<Vec<u8>> = None;
    let mut dump_ost: Option<(Vec<u8>, Vec<u32>)> = None;
    let mut dump_status: Option<(Vec<u8>, Option<Vec<u8>>)> = None;
    let mut status_info: Option<(Vec<u8>, Option<Vec<u8>>)> = None;
    let (mut next_maint, mut get_next_maint, mut cancel_next_maint) = (0i64, false, false);
    let mut flags: u32 = 0;
    let (mut path_filter, mut class_filter, mut projid, mut count_min) = (Vec::new(), Vec::new(), -1i32, 0u32);
    let mut size_profile = Profile::default();
    let help = |out: &mut Out| out.write(&cat!(help::HELP_HEAD, bin, help_tail));
    let toplen = |a: &Option<Vec<u8>>, what: &str| -> Result<i32, ()> {
        match a {
            Some(v) => {
                let n = lamplighter_config::cvt::str2int(v);
                if n == -1 {
                    eprint(&cat!(b"Invalid parameter '", v, format!("' for --{what} option: positive integer expected\n")));
                    return Err(());
                }
                Ok(n)
            }
            None => Ok(DEFAULT_TOP_SIZE),
        }
    };
    let trunc = |v: &[u8], n: usize| v[..v.len().min(n - 1)].to_vec();
    while let Some((c, optarg)) = getopt.next() {
        let arg = || optarg.clone().unwrap_or_default();
        match c {
            c if c == b'a' as i32 => activity = true,
            c if c == b'P' as i32 => path_filter = trunc(&arg(), 4096),
            c if c == b'C' as i32 => {
                if class_info && !class_filter.is_empty() {
                    eprint(b"WARNING: --filter-class conflicts with --class-info parameter. ignored.\n");
                } else {
                    class_filter = trunc(&arg(), 1024);
                }
            }
            c if c == b'p' as i32 => projid = lamplighter_config::cvt::str2int_atoi(&arg()),
            OPT_CLASS_INFO => {
                if class_info {
                    eprint(b"WARNING: --class-info parameter already specified on command line.\n");
                }
                class_info = true;
                if let Some(a) = &optarg {
                    if !class_filter.is_empty() {
                        eprint(b"WARNING: --class-info conflicts with --filter-class parameter. overriding filter.\n");
                    }
                    class_filter = trunc(a, 1024);
                }
            }
            OPT_PROJECT_INFO => {
                if project_info {
                    eprint(b"WARNING: --project-info parameter already specified on command line.\n");
                }
                project_info = true;
                if let Some(a) = &optarg {
                    if projid != 0 {
                        eprint(b"WARNING: --project-info conflicts with --filter-project parameter. overriding filter.\n");
                    }
                    projid = lamplighter_config::cvt::str2int_atoi(a);
                }
            }
            OPT_STATUS_INFO => {
                if status_info.is_some() {
                    eprint(b"WARNING: --status-info parameter already specified on command line.\n");
                }
                match tools::parse_status_arg("--status-info", optarg.as_deref(), false) {
                    Ok(x) => status_info = Some(x),
                    Err(rc) => return rc,
                }
            }
            c if c == b'i' as i32 => fs_info = true,
            c if c == b'e' as i32 => entry_info = Some(trunc(&arg(), 4096)),
            c if c == b'u' as i32 => {
                user_info = true;
                if let Some(a) = &optarg {
                    user_name = trunc(a, 256);
                }
            }
            c if c == b'g' as i32 => {
                group_info = true;
                if let Some(a) = &optarg {
                    group_name = trunc(a, 256);
                }
            }
            c if c == b'D' as i32 => dump_all = true,
            OPT_DUMP_USER => dump_user = Some(trunc(&arg(), 256)),
            OPT_DUMP_GROUP => dump_group = Some(trunc(&arg(), 256)),
            OPT_DUMP_OST if LUSTRE => {
                let a = arg();
                match lamplighter_tools::range2list(&a) {
                    Some(set) => dump_ost = Some((trunc(&a, 256), set)),
                    None => {
                        eprint(&cat!(b"Invalid value '", a,
                            b"' for --dump-ost option: integer or set expected (e.g. 2 or 3,5-8,10-12).\n"));
                        return 1;
                    }
                }
            }
            OPT_DUMP_STATUS => match tools::parse_status_arg("--dump-status", optarg.as_deref(), true) {
                Ok(x) => dump_status = Some(x),
                Err(rc) => return rc,
            },
            c if c == b'd' as i32 => match toplen(&optarg, "topdirs") {
                Ok(n) => topdirs = n,
                Err(()) => return 1,
            },
            c if c == b's' as i32 => match toplen(&optarg, "topsize") {
                Ok(n) => topsize = n,
                Err(()) => return 1,
            },
            c if c == b'o' as i32 => match toplen(&optarg, "oldest-files") {
                Ok(n) => old_files = n,
                Err(()) => return 1,
            },
            c if c == b'O' as i32 => match toplen(&optarg, "oldest-empty-dirs") {
                Ok(n) => old_dirs = n,
                Err(()) => return 1,
            },
            c if c == b'U' as i32 => match toplen(&optarg, "topusers") {
                Ok(n) => topuser = n,
                Err(()) => return 1,
            },
            c if c == b'R' as i32 => deferred_rm = true,
            CLEAR_NEXT_MAINT => {
                cancel_next_maint = true;
                get_next_maint = true;
            }
            SET_NEXT_MAINT => {
                if let Some(a) = &optarg {
                    next_maint = reports::str2date(a);
                    if next_maint == -1 {
                        eprint(b"Invalid date format: yyyymmdd[HH[MM[SS]]] expected\n");
                        return 1;
                    }
                }
                get_next_maint = true;
            }
            c if c == b'f' as i32 => config = trunc(&arg(), 1024),
            c if c == b'l' as i32 => {
                let a = arg();
                let l = str2debuglevel(&a);
                if l == -1 {
                    eprint(&cat!(b"Unsupported log level '", a, b"'. CRIT, MAJOR, EVENT, VERB, DEBUG or FULL expected.\n"));
                    return 1;
                }
                forced = Some(l);
            }
            c if c == b'r' as i32 => flags |= REVERSE,
            c if c == b'c' as i32 => flags |= CSV,
            c if c == b'q' as i32 => flags |= NOHEADER,
            c if c == b'h' as i32 => {
                help(out);
                return 0;
            }
            c if c == b'V' as i32 => {
                out.write(lamplighter_common::build::version_banner(Some("reporting tool")).as_bytes());
                return 0;
            }
            c if c == b'F' as i32 => flags |= NO_ACCT,
            c if c == b'S' as i32 => flags |= SPLITUSERGROUP,
            c if c == b'J' as i32 => flags |= SPLITUSERPROJ,
            OPT_BY_COUNT => flags |= BY_COUNT,
            OPT_BY_AVGSIZE => flags |= BY_AVGSIZE,
            OPT_BY_SZ_RATIO => {
                flags |= BY_SZRATIO | SPROF;
                if parse_size_range(&arg(), &mut size_profile).is_err() {
                    return 1;
                }
            }
            OPT_COUNT_MIN => count_min = lamplighter_config::cvt::str2int_atoi(&arg()) as u32,
            OPT_SIZE_PROFILE => flags |= SPROF,
            _ => {
                help(out);
                return 1;
            }
        }
    }
    if let Some(extra) = getopt.rest().first() {
        eprint(&cat!(b"Error: unexpected argument on command line: ", extra, b"\n"));
        return 1;
    }
    if size_profile.range_ratio_len > 0 {
        size_profile.range_ratio_sort = Some(if flags & REVERSE != 0 { Sort::Asc } else { Sort::Desc });
    }
    if !activity && !fs_info && !user_info && !group_info && topsize == 0 && topuser == 0 && !dump_all
        && dump_user.is_none() && dump_group.is_none() && !class_info && entry_info.is_none() && !project_info
        && dump_status.is_none() && status_info.is_none() && topdirs == 0 && !deferred_rm && old_dirs == 0
        && old_files == 0 && dump_ost.is_none() && next_maint == 0 && !get_next_maint && !cancel_next_maint {
        help(out);
        return 1;
    }

    let (config, changed) = match tools::search_config(&config) {
        Ok(x) => x,
        Err(unmatched) => {
            eprint(&cat!(b"No config file (or too many) found matching ", unmatched, b"\n"));
            return 2;
        }
    };
    if changed {
        eprint(&cat!(b"Using config file '", config, b"'.\n"));
    }
    let loaded = match load_with(&config, ALWAYS, &LoadOptions { forced_level: forced, lenient: true, ..Default::default() }) {
        Ok(l) => l,
        Err(e) => {
            eprint(&cat!(b"Error reading configuration file '", config, b"': ", e.0, b"\n"));
            return 1;
        }
    };
    let mut log = loaded.log_state.clone();
    if forced.is_none() {
        log.set_debug_level(LVL_MAJOR);
    }
    // the streams as configured (C's lamplighter-report does not force
    // stderr, unlike lux-du and lux-find)
    log.initialize(bin.as_bytes(), &loaded.log.clone().unwrap_or_default());
    let g = loaded.global.clone().expect("the General module");
    let lmgr_cfg = loaded.lmgr.clone().expect("the ListManager module");
    let numbers = g.uid_gid_as_numbers;
    let (fs, fs_ok) = match FsInfo::init(&log, &g) {
        Ok(f) => (f, true),
        Err(rc) => {
            eprint(&cat!(b"Warning: cannot access filesystem ", g.fs_path, b" (", strerror(rc.abs()),
                b"), some reports may be incomplete or not available.\n"));
            (FsInfo::default(), false)
        }
    };
    let mut schema = Schema::new(&loaded.registry, numbers, g.lustre_projid);
    schema.fs_path = g.fs_path.clone();
    schema.root_id = fs.root_id;
    let rc = lamplighter_listmgr::init::init_report_only(&lmgr_cfg, &mut schema, &log);
    if rc != 0 {
        logs::display(&log, LVL_CRIT, REPORT_TAG, format!("Error initializing list manager: {} ({rc})", lmgr_err2str(rc)).as_bytes());
        return rc;
    }
    logs::display(&log, LVL_DEBUG, REPORT_TAG, b"ListManager successfully initialized");
    if check_last_fs(&lmgr_cfg, &g, &fs, &log) != 0 {
        return 1;
    }
    let lmgr = match Lmgr::init_access(&lmgr_cfg, &log) {
        Ok(l) => l,
        Err(rc) => {
            logs::display(&log, LVL_CRIT, REPORT_TAG, format!("Error {rc}: cannot connect to database").as_bytes());
            return rc;
        }
    };
    let mut r = Rep {
        lmgr, schema, log, g, fs, policies: loaded.policies.as_ref(), numbers, path_filter, class_filter, projid, count_min,
        size_profile, fs_ok, resolvable: None,
    };
    if activity {
        r.report_activity(out, flags);
    }
    if fs_info {
        r.report_fs_info(out, flags);
    }
    if let Some(e) = &entry_info {
        r.report_entry(out, e, flags);
    }
    if user_info {
        r.report_usergroup_info(out, (!user_name.is_empty()).then_some(user_name.as_slice()), flags);
    }
    if group_info {
        r.report_usergroup_info(out, (!group_name.is_empty()).then_some(group_name.as_slice()), flags | GROUP);
    }
    if class_info {
        r.report_groupby(out, ATTR_INDEX_FILECLASS, flags);
    }
    if project_info {
        r.report_groupby(out, ATTR_INDEX_PROJID, flags);
    }
    if topdirs != 0 {
        r.report_topdirs(out, topdirs as u32, flags);
    }
    if topsize != 0 {
        r.report_topsize(out, topsize as u32, flags);
    }
    if old_files != 0 {
        r.report_oldest(out, false, old_files as u32, flags);
    }
    if old_dirs != 0 {
        r.report_oldest(out, true, old_dirs as u32, flags);
    }
    if topuser != 0 {
        r.report_topuser(out, topuser as u32, flags);
    }
    if deferred_rm {
        r.report_deferred_rm(out, flags);
    }
    if dump_all {
        r.dump_entries(out, reports::Dump::All, flags);
    }
    if let Some(u) = &dump_user {
        r.dump_entries(out, reports::Dump::User(u.clone()), flags);
    }
    if let Some(gr) = &dump_group {
        r.dump_entries(out, reports::Dump::Group(gr.clone()), flags);
    }
    if let Some((s, set)) = &dump_ost {
        r.dump_entries(out, reports::Dump::Ost(s.clone(), set.clone()), flags);
    }
    let reg = &loaded.registry;
    if let Some((name, value)) = &dump_status {
        match tools::check_status_args(reg, r.policies, name, value.as_deref()) {
            Ok((smi, v)) => r.dump_entries(out, reports::Dump::Status(smi, v), flags),
            Err(rc) => return rc,
        }
    }
    if let Some((name, value)) = &status_info {
        match tools::check_status_args(reg, r.policies, name, value.as_deref()) {
            Ok((smi, v)) => r.report_status_info(out, smi, v.as_deref(), flags),
            Err(rc) => return rc,
        }
    }
    if cancel_next_maint {
        r.maintenance_set(flags, 0);
    }
    if next_maint != 0 {
        r.maintenance_set(flags, next_maint);
    }
    if get_next_maint {
        r.maintenance_get(out, flags);
    }
    let _ = LVL_MAJOR;
    0
}
