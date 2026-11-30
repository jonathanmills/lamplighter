// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/robinhood/rbh_du.c and the helpers it
// uses in src/robinhood/cmd_helpers.c and src/common/rbh_misc.c
// (SearchConfig) (Copyright (C) CEA/DAM, CeCILL-C).
//
// This software is governed by the CeCILL-C license under French law and
// abiding by the rules of distribution of free software (see LICENSE).

//! lux-du: disk usage of filesystem trees, from Lamplighter's database
//! (stage 2b of doc/RUST-PLAN.md). The same options, output, messages and
//! exit codes as the C lux-du of Lamplighter 1.0, and the same SQL.
//!
//! As decided for the read-only tools (doc/RUST-PLAN.md), the
//! configuration loads leniently: an unknown user or group in a policy
//! condition is reported, not fatal, since lux-du never acts on files.

use std::ffi::{CStr, CString};
use std::io::Write;
use std::os::raw::{c_char, c_int};
use std::os::unix::ffi::OsStrExt;

use lamplighter_config::attrs::*;
use lamplighter_config::boolexpr::{self, BoolOp, Comp, Crit, Node, Triplet, Value};
use lamplighter_config::cat;
use lamplighter_config::load::{load_with, LoadOptions, ALWAYS};
use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_DEBUG, LVL_FULL, LVL_MAJOR, LVL_VERB};
use lamplighter_config::modules::{str2debuglevel, GlobalConfig};
use lamplighter_listmgr::attrset::{db2type, stat2attrs, AttrSet, TYPE_DB_NAMES};
use lamplighter_listmgr::filter::{self, Cmp, FValue, Filter};
use lamplighter_listmgr::fsinfo::{EntryId, FsInfo};
use lamplighter_listmgr::get::{self, Wagon};
use lamplighter_listmgr::lmgr::{check_last_fs, Lmgr};
use lamplighter_listmgr::matching::{entry_matches, Match, MatchCtx};
use lamplighter_listmgr::report::{self, Field, ReportType, Sort};
use lamplighter_listmgr::schema::Schema;

const DU_TAG: &str = "du";
const TYPE_HELP: &str = "'f' (file), 'd' (dir), 'l' (symlink), 'b' (block), 'c' (char), 'p' (named pipe/FIFO), 's' (socket)";
const KB: u64 = 1024;
const MB: u64 = KB * KB;
const GB: u64 = KB * MB;
const TB: u64 = KB * GB;
const PB: u64 = KB * TB;
const EB: u64 = KB * PB;
const DEV_BSIZE: u64 = 512;

#[derive(Clone, Copy, PartialEq, Eq)]
enum What {
    Usage,
    Count,
    Size,
    Details,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum How {
    Byte,
    Kilo,
    Mega,
    Human,
}

struct Opts {
    user: Option<Vec<u8>>,
    group: Option<Vec<u8>>,
    type_: Option<&'static str>,
    status: Option<(Vec<u8>, Vec<u8>)>,
    what: What,
    how: How,
    sum: bool,
}

/// stats_du_t, by type (TYPE_NONE .. TYPE_SOCK)
#[derive(Clone, Copy, Default)]
struct Stat {
    count: u64,
    blocks: u64,
    size: u64,
}

const TYPE_COUNT: usize = 8;
const STAT_NAMES: [&str; TYPE_COUNT] = ["?", "symlink", "dir", "file", "chr", "blk", "fifo", "sock"];

/// The output (printf to stdout, buffered as stdio is)
struct Out(std::io::BufWriter<std::io::Stdout>);

impl Out {
    fn write(&mut self, b: &[u8]) {
        let _ = self.0.write_all(b);
    }
    fn flush(&mut self) {
        let _ = self.0.flush();
    }
}

fn c_fmt(format: &[u8], v: f64) -> String {
    String::from_utf8_lossy(&lamplighter_config::cvt::fmt_f64(format, v)).into_owned()
}

impl Opts {
    /// sprint_size
    fn size(&self, sz: u64) -> String {
        match self.how {
            How::Byte => sz.to_string(),
            How::Kilo => (sz / KB + (sz % KB != 0) as u64).to_string(),
            How::Mega => (sz / MB + (sz % MB != 0) as u64).to_string(),
            How::Human => {
                let f = sz as f64;
                if sz < KB {
                    sz.to_string()
                } else if sz < MB {
                    c_fmt(b"%.1fK\0", f / KB as f64)
                } else if sz < GB {
                    c_fmt(b"%.1fM\0", f / MB as f64)
                } else if sz < TB {
                    c_fmt(b"%.1fG\0", f / GB as f64)
                } else if sz < PB {
                    c_fmt(b"%.1fT\0", f / TB as f64)
                } else if sz < EB {
                    c_fmt(b"%.1fP\0", f / PB as f64)
                } else {
                    c_fmt(b"%.1fE\0", f / EB as f64)
                }
            }
        }
    }

    /// print_stats
    fn print(&self, out: &mut Out, name: &[u8], st: &[Stat; TYPE_COUNT]) {
        match self.what {
            What::Details => {
                out.write(&cat!(name, b"\n"));
                for (i, s) in st.iter().enumerate() {
                    if s.count > 0 {
                        out.write(format!("\t{} count:{}, size:{}, spc_used:{}\n", STAT_NAMES[i], s.count, self.size(s.size),
                            self.size(s.blocks.wrapping_mul(DEV_BSIZE))).as_bytes());
                    }
                }
            }
            What::Usage | What::Size => {
                let mut total: u64 = 0;
                for s in st.iter().filter(|s| s.count > 0) {
                    total = total.wrapping_add(if self.what == What::Usage { s.blocks.wrapping_mul(DEV_BSIZE) } else { s.size });
                }
                out.write(&cat!(self.size(total), b"\t", name, b"\n"));
            }
            What::Count => {
                let total: u64 = st.iter().fold(0u64, |a, s| a.wrapping_add(s.count));
                out.write(&cat!(total.to_string(), b"\t", name, b"\n"));
            }
        }
    }
}

fn help(bin: &str) -> String {
    const B: &str = "\x1b[1m";
    const B_: &str = "\x1b[m";
    const U: &str = "\x1b[4m";
    const U_: &str = "\x1b[0m";
    format!("{B}Usage:{B_} {bin} [options] [path|fid]\n\
\n\
{B}Filters:{B_}\n    {B}-u{B_} {U}user{U_}\n    {B}-g{B_} {U}group{U_}\n    {B}-t{B_} {U}type{U_}\n       {TYPE_HELP}\n    {B}-S{B_} {U}<status_name>{U_}:{U}<status_value>{U_}\n\
\n\
{B}Output options:{B_}\n    {B}-s{B_}, {B}--sum{B_}\n       display total instead of stats per argument\n    {B}-c{B_}, {B}--count{B_}\n       display entry count instead of disk usage\n    {B}-b{B_}, {B}--bytes{B_}\n       display size instead of disk usage (display in bytes)\n    {B}-k{B_}, {B}--kilo{B_}\n       display disk usage in blocks of 1K (default)\n    {B}-m{B_}, {B}--mega{B_}\n       display disk usage in blocks of 1M\n    {B}-H{B_}, {B}--human-readable{B_}\n       display in human readable format (e.g 512K 123.7M)\n    {B}-d{B_}, {B}--details{B_}\n       show detailed stats: type, count, size, disk usage\n       (display in bytes by default)\n\
\n\
{B}Program options:{B_}\n    {B}-f{B_} {U}config_file{U_}\n    {B}-l{B_} {U}log_level{U_}\n    {B}-h{B_}, {B}--help{B_}\n        Display a short help about command line options.\n    {B}-V{B_}, {B}--version{B_}\n        Display version info\n")
}

/// opt2type
fn opt2type(s: &[u8]) -> Option<&'static str> {
    if s.len() != 1 {
        return None;
    }
    Some(match s[0] {
        b'b' => "blk",
        b'c' => "chr",
        b'd' => "dir",
        b'p' => "fifo",
        b'f' => "file",
        b'l' => "symlink",
        b's' => "sock",
        _ => return None,
    })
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

/// SearchConfig: the configuration file to use. Err(unmatched) when none
/// (or several) match.
fn search_config(cfg_in: &[u8]) -> Result<(Vec<u8>, bool), Vec<u8>> {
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

fn strerror(e: i32) -> String {
    // SAFETY: strerror returns a valid C string.
    unsafe { CStr::from_ptr(libc::strerror(e)).to_string_lossy().into_owned() }
}

/// lmgr_err2str
fn lmgr_err2str(rc: i32) -> &'static str {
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

/// The program's state, once the configuration and the database are set.
struct Du<'r> {
    opts: Opts,
    log: LogState,
    g: GlobalConfig,
    fs: FsInfo,
    schema: Schema<'r>,
    lmgr: Lmgr,
    smi: Option<u32>,
    expr: Option<Node>,
    entry_filter: Filter,
    parent_filter: Filter,
    query_mask: AttrMask,
    numbers: bool,
}

const DISP_MASK: u32 = mask(ATTR_INDEX_TYPE) | mask(ATTR_INDEX_BLOCKS) | mask(ATTR_INDEX_SIZE);

fn dir_info() -> [Field; 4] {
    [
        Field { attr: ATTR_INDEX_TYPE, kind: ReportType::GroupBy, sort: Sort::None },
        Field { attr: 0, kind: ReportType::Count, sort: Sort::None },
        Field { attr: ATTR_INDEX_BLOCKS, kind: ReportType::Sum, sort: Sort::None },
        Field { attr: ATTR_INDEX_SIZE, kind: ReportType::Sum, sort: Sort::None },
    ]
}

/// sscanf(s, SFID): "0X<hex>/<dec>"
fn scan_sfid(s: &[u8]) -> Option<EntryId> {
    let c = CString::new(lamplighter_config::cstr(s)).ok()?;
    let (mut k, mut i): (u64, u64) = (0, 0);
    // SAFETY: the format matches the two arguments.
    let n = unsafe {
        libc::sscanf(c.as_ptr(), b"0X%lX/%lu\0".as_ptr() as *const c_char, &mut k as *mut u64, &mut i as *mut u64)
    };
    if n == 2 { Some(EntryId { fs_key: k, inode: i }) } else { None }
}

fn lstat(p: &[u8]) -> Option<libc::stat> {
    let c = CString::new(lamplighter_config::cstr(p)).ok()?;
    // SAFETY: a valid path and buffer.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        (libc::lstat(c.as_ptr(), &mut st) == 0).then_some(st)
    }
}

impl Du<'_> {
    fn display(&self, level: i32, msg: &[u8]) {
        logs::display(&self.log, level, DU_TAG, msg);
    }

    /// Path2Id
    fn path2id(&self, path: &[u8]) -> Result<EntryId, i32> {
        let c = CString::new(lamplighter_config::cstr(path)).map_err(|_| -libc::EINVAL)?;
        // SAFETY: realpath(path, NULL) allocates the result, freed below.
        let rpath = unsafe {
            let r = libc::realpath(c.as_ptr(), std::ptr::null_mut());
            if r.is_null() {
                let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                logs::display(&self.log, LVL_CRIT, "Path2Id", &cat!(b"Error in realpath(", path, b"): ", strerror(e)));
                return Err(-e);
            }
            let v = CStr::from_ptr(r).to_bytes().to_vec();
            libc::free(r as *mut libc::c_void);
            v
        };
        if rpath.len() >= 4096 {
            logs::display(&self.log, LVL_CRIT, "Path2Id", b"Path length is too long!");
            return Err(-libc::ENAMETOOLONG);
        }
        let mnt = &self.fs.mount_point;
        if !rpath.starts_with(mnt) {
            let mnts: &[u8] = if mnt.is_empty() { b"(null)" } else { mnt };
            if rpath.as_slice() != lamplighter_config::cstr(path) {
                logs::display(&self.log, LVL_CRIT, "Path2Id", &cat!(b"Error: ", path, b" (", rpath,
                    b") is not under filesystem root ", mnts));
            } else {
                logs::display(&self.log, LVL_CRIT, "Path2Id", &cat!(b"Error: ", path, b" is not under filesystem root ", mnts));
            }
            return Err(-libc::EINVAL);
        }
        self.fs.path2id(&self.log, path)
    }

    /// retrieve_root_id
    fn root_id(&mut self) -> Result<EntryId, i32> {
        if let Ok(v) = self.lmgr.get_var("RootId") {
            if let Some(id) = scan_sfid(&v) {
                return Ok(id);
            }
        }
        let p = self.g.fs_path.clone();
        self.path2id(&p).map_err(|rc| {
            self.display(LVL_MAJOR, &cat!(b"Can't access filesystem's root ", p, b": ", strerror(-rc)));
            rc
        })
    }

    fn add_stats(&self, st: &mut [Stat; TYPE_COUNT], id: &EntryId, a: &AttrSet) {
        let ctx = MatchCtx { log: &self.log, uid_gid_as_numbers: self.numbers, smi: self.smi };
        let matches = match &self.expr {
            None => true,
            Some(e) => entry_matches(&ctx, id, a, e) == Match::Match,
        };
        if matches {
            let s = &mut st[db2type(&a.type_)];
            s.count += 1;
            s.blocks = s.blocks.wrapping_add(a.blocks);
            s.size = s.size.wrapping_add(a.size);
        }
    }

    fn sum_report(&mut self, st: &mut [Stat; TYPE_COUNT], use_parent: bool) -> i32 {
        let filter = if use_parent { &mut self.parent_filter } else { &mut self.entry_filter };
        sum_report(&mut self.lmgr, &self.schema, filter, self.numbers, st)
    }

    /// dircb: sum the entries of each directory
    fn dircb(&mut self, ids: &[Wagon], st: &mut [Stat; TYPE_COUNT]) -> i32 {
        dircb(&mut self.lmgr, &self.schema, &mut self.parent_filter, &self.log, self.numbers, ids, st)
    }

    /// list_all: du of the whole filesystem
    fn list_all(&mut self, out: &mut Out, st: &mut [Stat; TYPE_COUNT], display: bool) -> i32 {
        let root_id = self.root_id().unwrap_or_default();
        let mut a = AttrSet::default();
        a.mask.set_index(ATTR_INDEX_FULLPATH);
        a.fullpath = self.g.fs_path.clone();
        if let Some(stt) = lstat(&self.g.fs_path) {
            stat2attrs(&stt, &mut a, self.numbers, self.g.last_access_only_atime);
        }
        self.add_stats(st, &root_id, &a);
        if self.sum_report(st, false) != 0 {
            return -1;
        }
        if display {
            self.opts.print(out, &self.g.fs_path, st);
        }
        0
    }

    /// rbh_scrub with dircb: the subdirectories of `roots`, summed
    fn scrub(&mut self, roots: &[Wagon], st: &mut [Stat; TYPE_COUNT]) -> i32 {
        let Du { lmgr, schema, parent_filter, log, numbers, .. } = self;
        let (schema, log, numbers) = (&*schema, &*log, *numbers);
        let mut cb = |lm: &mut Lmgr, ids: &[Wagon]| dircb(lm, schema, parent_filter, log, numbers, ids, st);
        get::scrub(lmgr, schema, roots, AttrMask::std(DISP_MASK), numbers, &mut cb)
    }

    /// list_content: du of each argument
    fn list_content(&mut self, out: &mut Out, args: &[Vec<u8>]) -> i32 {
        let mut st = [Stat::default(); TYPE_COUNT];
        let root_id = match self.root_id() {
            Ok(id) => id,
            Err(rc) => return rc,
        };
        let mut ids: Vec<Wagon> = Vec::new();
        let mut names: Vec<Option<Vec<u8>>> = Vec::new();
        for arg in args {
            if !self.opts.sum {
                st = [Stat::default(); TYPE_COUNT];
            }
            let (id, is_id, rc) = match scan_sfid(arg) {
                Some(id) => (id, true, 0),
                None => match self.path2id(arg) {
                    Ok(id) => (id, false, 0),
                    Err(rc) => (EntryId::default(), false, rc),
                },
            };
            if rc != 0 {
                self.display(LVL_MAJOR, &cat!(b"Invalid parameter: ", arg, b": ", strerror(-rc)));
                return rc;
            }
            let fullname = if is_id { None } else { Some(arg.clone()) };
            ids.push(Wagon { id, fullname: fullname.clone().unwrap_or_default() });
            names.push(fullname.clone());
            if id == root_id {
                self.display(LVL_DEBUG, b"Optimization: command argument is filesystem's root: performing bulk sum in DB");
                let display = !self.opts.sum;
                let rc = self.list_all(out, &mut st, display);
                if rc != 0 {
                    return rc;
                }
                continue;
            }
            let mut a = AttrSet { mask: AttrMask::std(DISP_MASK).or(&self.query_mask), ..AttrSet::default() };
            let numbers = self.numbers;
            let rc = get::get(&mut self.lmgr, &self.schema, &id, &mut a, numbers);
            let w = ids.last().cloned().expect("pushed");
            if rc.is_ok() {
                self.dircb(std::slice::from_ref(&w), &mut st);
            } else {
                self.display(LVL_VERB, &cat!(b"Notice: no attrs in DB for ", arg));
                if !is_id {
                    a.mask.set_index(ATTR_INDEX_FULLPATH);
                    a.fullpath = arg.clone();
                    if let Some(stt) = lstat(arg) {
                        stat2attrs(&stt, &mut a, self.numbers, self.g.last_access_only_atime);
                    }
                }
                self.dircb(std::slice::from_ref(&w), &mut st);
            }
            self.add_stats(&mut st, &id, &a);
            if !self.opts.sum {
                let rc = self.scrub(std::slice::from_ref(&w), &mut st);
                if rc != 0 {
                    return rc;
                }
                let name: &[u8] = fullname.as_deref().unwrap_or(b"(null)");
                self.opts.print(out, name, &st);
            }
        }
        if self.opts.sum {
            let rc = self.scrub(&ids, &mut st);
            if rc != 0 {
                return rc;
            }
            self.opts.print(out, b"total", &st);
        }
        0
    }
}

/// A report of `dir_info` on the entries matching `filter`, added to `st`.
fn sum_report(lmgr: &mut Lmgr, schema: &Schema, filter: &mut Filter, numbers: bool, st: &mut [Stat; TYPE_COUNT]) -> i32 {
    let fields = dir_info();
    let mut rep = match report::report(lmgr, schema, &fields, Some(filter), false, numbers) {
        Ok(r) => r,
        Err(_) => return -1,
    };
    while let Ok(Some(row)) = rep.next(lmgr, numbers) {
        let s = &mut st[db2type(row[0].text())];
        s.count = s.count.wrapping_add(row[1].biguint());
        s.blocks = s.blocks.wrapping_add(row[2].biguint());
        s.size = s.size.wrapping_add(row[3].biguint());
    }
    0
}

/// dircb: sum the entries of each directory (parent_id filter)
fn dircb(lmgr: &mut Lmgr, schema: &Schema, parent_filter: &mut Filter, log: &LogState, numbers: bool, ids: &[Wagon],
         st: &mut [Stat; TYPE_COUNT]) -> i32 {
    for w in ids {
        if let Err(rc) = parent_filter.add_or_replace(log, ATTR_INDEX_PARENT_ID, Cmp::Equal, FValue::Id(w.id), 0) {
            return rc;
        }
        if sum_report(lmgr, schema, parent_filter, numbers, st) != 0 {
            return -1;
        }
    }
    0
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
    static mut optarg: *mut c_char;
    static mut optind: c_int;
}

fn main() {
    let argv0 = std::env::args_os().next().map(|a| a.as_bytes().to_vec()).unwrap_or_default();
    let bin = String::from_utf8_lossy(argv0.rsplit(|&c| c == b'/').next().unwrap_or(b"")).into_owned();
    let mut out = Out(std::io::BufWriter::new(std::io::stdout()));
    let code = run(&bin, &mut out);
    out.flush();
    std::process::exit(code);
}

/// The C main(), returning its exit status.
fn run(bin: &str, out: &mut Out) -> i32 {
    // argv for getopt_long, which permutes it in place
    let cargs: Vec<CString> = std::env::args_os().map(|a| CString::new(a.as_bytes()).unwrap_or_default()).collect();
    let mut argv: Vec<*mut c_char> = cargs.iter().map(|c| c.as_ptr() as *mut c_char).collect();
    argv.push(std::ptr::null_mut());
    let names = ["user", "group", "type", "status", "sum", "count", "bytes", "kilo", "mega", "human-readable", "details",
                 "config-file", "log-level", "help", "version"];
    let cnames: Vec<CString> = names.iter().map(|n| CString::new(*n).expect("no NUL")).collect();
    let spec: [(c_int, u8); 15] = [(1, b'u'), (1, b'g'), (1, b't'), (1, b'S'), (0, b's'), (0, b'c'), (0, b'b'), (0, b'k'),
        (0, b'm'), (0, b'H'), (0, b'd'), (1, b'f'), (1, b'l'), (0, b'h'), (0, b'V')];
    let mut longopts: Vec<LongOpt> = spec.iter().zip(&cnames)
        .map(|(&(has_arg, val), n)| LongOpt { name: n.as_ptr(), has_arg, flag: std::ptr::null_mut(), val: val as c_int })
        .collect();
    longopts.push(LongOpt { name: std::ptr::null(), has_arg: 0, flag: std::ptr::null_mut(), val: 0 });
    let short = CString::new("u:g:t:S:scbkmHdf:l:hV").expect("no NUL");
    let mut o = Opts { user: None, group: None, type_: None, status: None, what: What::Usage, how: How::Kilo, sum: false };
    let mut config: Vec<u8> = Vec::new();
    let mut forced: Option<i32> = None;
    loop {
        let mut idx: c_int = 0;
        // SAFETY: argv is NULL-terminated and outlives the parsing; the
        // option table ends with a zero entry.
        let c = unsafe { getopt_long((argv.len() - 1) as c_int, argv.as_ptr(), short.as_ptr(), longopts.as_ptr(), &mut idx) };
        if c == -1 {
            break;
        }
        // SAFETY: getopt_long sets optarg for options with an argument.
        let arg = || unsafe { if optarg.is_null() { Vec::new() } else { CStr::from_ptr(optarg).to_bytes().to_vec() } };
        match c as u8 {
            b's' => o.sum = true,
            b'c' => o.what = What::Count,
            b'b' => {
                if o.what == What::Usage {
                    o.what = What::Size;
                }
                if o.how == How::Kilo {
                    o.how = How::Byte;
                }
            }
            b'k' => o.how = How::Kilo,
            b'm' => o.how = How::Mega,
            b'd' => {
                o.what = What::Details;
                if o.how == How::Kilo {
                    o.how = How::Byte;
                }
            }
            b'H' => o.how = How::Human,
            b'u' => o.user = Some(arg()),
            b'g' => o.group = Some(arg()),
            b't' => {
                let a = arg();
                match opt2type(&a) {
                    Some(t) => o.type_ = Some(t),
                    None => {
                        out.flush();
                        let _ = std::io::stderr().write_all(&cat!(b"invalid type '", a, b"': expected types: ", TYPE_HELP, b".\n"));
                        return 1;
                    }
                }
            }
            b'S' => {
                // parse_status_arg("-status", arg, mandatory value)
                let a = arg();
                let Some(colon) = a.iter().position(|&c| c == b':') else {
                    eprintln!("Invalid argument for -status: <status_name>:<status_value> expected");
                    return libc::EINVAL;
                };
                let mut name = a[..colon].to_vec();
                let value = a[colon + 1..].to_vec();
                if name.is_empty() {
                    eprintln!("Invalid argument for -status: <status_name>:<status_value> expected");
                    return libc::EINVAL;
                }
                if name.len() > 7 && name.ends_with(b"_status") {
                    name.truncate(name.len() - 7);
                }
                o.status = Some((name, value));
            }
            b'f' => {
                let a = arg();
                config = a[..a.len().min(1023)].to_vec();
            }
            b'l' => {
                let a = arg();
                let l = str2debuglevel(&a);
                if l == -1 {
                    let _ = std::io::stderr().write_all(&cat!(b"Unsupported log level '", a,
                        b"'. CRIT, MAJOR, EVENT, VERB, DEBUG or FULL expected.\n"));
                    return 1;
                }
                forced = Some(l);
            }
            b'h' => {
                out.write(help(bin).as_bytes());
                return 0;
            }
            b'V' => {
                out.write(lamplighter_common::build::version_banner(Some("'du' command")).as_bytes());
                return 0;
            }
            _ => {
                out.write(help(bin).as_bytes());
                return 1;
            }
        }
    }
    // SAFETY: getopt_long is done; optind indexes the permuted argv.
    let first = unsafe { optind } as usize;
    let rest: Vec<Vec<u8>> = argv[first..argv.len() - 1].iter()
        // SAFETY: entries of argv are the C strings above.
        .map(|&p| unsafe { CStr::from_ptr(p) }.to_bytes().to_vec()).collect();

    let (config, changed) = match search_config(&config) {
        Ok(x) => x,
        Err(unmatched) => {
            let _ = std::io::stderr().write_all(&cat!(b"No config file (or too many) found matching ", unmatched, b"\n"));
            return 2;
        }
    };
    if changed {
        let _ = std::io::stderr().write_all(&cat!(b"Using config file '", config, b"'.\n"));
    }
    let loaded = match load_with(&config, ALWAYS, &LoadOptions { forced_level: forced, lenient: true }) {
        Ok(l) => l,
        Err(e) => {
            let _ = std::io::stderr().write_all(&cat!(b"Error reading configuration file '", config, b"': ", e.0, b"\n"));
            return 1;
        }
    };
    let mut log = loaded.log_state.clone();
    if forced.is_none() {
        log.debug_level = LVL_MAJOR;
    }
    log.initialize(bin.as_bytes());
    let g = loaded.global.clone().expect("the General module");
    let lmgr_cfg = loaded.lmgr.clone().expect("the ListManager module");
    let numbers = g.uid_gid_as_numbers;

    let fs = match FsInfo::init(&log, &g) {
        Ok(f) => f,
        Err(rc) => {
            let _ = std::io::stderr().write_all(&cat!(b"WARNING: cannot access filesystem ", g.fs_path, b" (",
                strerror(rc.abs()), b"), du output may be wrong or incomplete.\n"));
            FsInfo::default()
        }
    };
    let mut schema = Schema::new(&loaded.registry, numbers, g.lustre_projid);
    let rc = lamplighter_listmgr::init::init_report_only(&lmgr_cfg, &mut schema, &log);
    if rc != 0 {
        logs::display(&log, LVL_CRIT, DU_TAG, format!("Error initializing list manager: {} ({rc})", lmgr_err2str(rc)).as_bytes());
        return rc;
    }
    logs::display(&log, LVL_DEBUG, DU_TAG, b"ListManager successfully initialized");
    if check_last_fs(&lmgr_cfg, &g, &fs, &log) != 0 {
        return 1;
    }
    let lmgr = match Lmgr::init_access(&lmgr_cfg, &log) {
        Ok(l) => l,
        Err(rc) => {
            logs::display(&log, LVL_CRIT, DU_TAG, format!("Error {rc}: cannot connect to database").as_bytes());
            return rc;
        }
    };

    // check_status_args
    let mut smi = None;
    let mut status_value = Vec::new();
    if let Some((name, value)) = &o.status {
        let reg = &loaded.registry;
        let found = match reg.by_name(name) {
            Some(s) => Some(s.smi_index),
            None => {
                let pols = loaded.policies.as_ref().expect("the policies module");
                match pols.policy_list.iter().find(|p| lamplighter_config::cvt::eq_nocase(&p.name, name)) {
                    Some(p) => match p.status_mgr {
                        Some(s) => Some(s),
                        None => {
                            let _ = std::io::stderr().write_all(&cat!(b"ERROR: policy '", name, b"' doesn't manage status\n"));
                            return -libc::ENOENT;
                        }
                    },
                    None => {
                        let _ = std::io::stderr().write_all(&cat!(b"ERROR: status manager or policy '", name,
                            b"' is not defined\n"));
                        return -libc::EINVAL;
                    }
                }
            }
        };
        smi = found;
        status_value = value.clone();
        if !value.is_empty() {
            let sm = reg.smi(smi.expect("found")).sm;
            match sm.status(value) {
                Some(v) => status_value = v.as_bytes().to_vec(),
                None => {
                    let allowed = sm.allowed();
                    let _ = std::io::stderr().write_all(&cat!(b"ERROR: unexpected value for ", name, b"_status: '", value,
                        b"'. Expected values are: ", &allowed[..allowed.len().min(1023)], b"\n"));
                    return -libc::EINVAL;
                }
            }
        }
    }

    // mkfilters
    let mut expr: Option<Node> = None;
    let mut query_mask = AttrMask::NULL;
    let append = |t: Triplet, expr: &mut Option<Node>| {
        let c = Node::Condition(Box::new(t));
        *expr = Some(match expr.take() {
            None => c,
            Some(prev) => Node::Binary(BoolOp::And, Box::new(prev), Box::new(c)),
        });
    };
    let atoi = |s: &[u8]| lamplighter_config::cvt::str2int_atoi(s);
    for (who, crit, idx) in [(&o.user, Crit::Owner, ATTR_INDEX_UID), (&o.group, Crit::Group, ATTR_INDEX_GID)] {
        if let Some(v) = who {
            let (op, val) = if numbers { (Comp::Equal, Value::Int(atoi(v) as u32)) } else { (Comp::Like, Value::Str(v.clone())) };
            append(Triplet { flags: 0, crit, attr_name: Vec::new(), op, val }, &mut expr);
            query_mask.std |= mask(idx);
        }
    }
    if let Some(t) = o.type_ {
        let ty = TYPE_DB_NAMES.iter().position(|n| *n == t).unwrap_or(0) as i32;
        append(Triplet { flags: 0, crit: Crit::Type, attr_name: Vec::new(), op: Comp::Equal, val: Value::Type(ty) }, &mut expr);
        query_mask.std |= mask(ATTR_INDEX_TYPE);
    }
    if o.status.is_some() {
        append(Triplet { flags: 0, crit: Crit::Status, attr_name: Vec::new(), op: Comp::Equal, val: Value::Str(status_value) },
               &mut expr);
        query_mask.status |= 1 << smi.expect("status manager");
    }
    let (mut entry_filter, mut parent_filter) = (Filter::default(), Filter::default());
    if let Some(e) = &expr {
        if let Some(s) = boolexpr::to_str(e, numbers) {
            if !s.is_empty() {
                logs::display(&log, LVL_FULL, DU_TAG, &cat!(b"Expression matching: ", &s[..s.len().min(4095)]));
            }
        }
        let ctx = filter::Ctx { schema: &schema, log: &log, fs_path: &g.fs_path, smi };
        let _ = filter::convert_boolexpr(&ctx, e, &mut entry_filter, 0, BoolOp::And, numbers);
        let _ = filter::convert_boolexpr(&ctx, e, &mut parent_filter, 0, BoolOp::And, numbers);
    }

    let mut du = Du {
        opts: o, log, g, fs, schema, lmgr, smi, expr, entry_filter, parent_filter, query_mask, numbers,
    };
    if rest.is_empty() {
        let mut st = [Stat::default(); TYPE_COUNT];
        du.list_all(out, &mut st, true)
    } else {
        du.list_content(out, &rest)
    }
}
