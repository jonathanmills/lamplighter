// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/robinhood/rbh_find.c (rbh-find)
// (Copyright (C) CEA/DAM, CeCILL-C).
//
// This software is governed by the CeCILL-C license under French law and
// abiding by the rules of distribution of free software (see LICENSE).

//! `lux-find`: find entries in Lamplighter's database, like find(1).
//! A translation of the C tool (stage 3 of doc/RUST-PLAN.md): the same
//! options (glibc's getopt_long_only), output, messages, SQL and exit
//! codes. Lustre-only options (-ost, -pool, -projid, -lsost) are not in
//! this POSIX build, as in C.

mod help;
mod printf;

use lamplighter_config::attrs::*;
use lamplighter_config::boolexpr::{self, BoolOp, Comp, Crit, Node, Triplet, Value, CMP_FLG_INSENSITIVE};
use lamplighter_config::cat;
use lamplighter_config::load::{load_with, LoadOptions, ALWAYS};
use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_DEBUG, LVL_FULL, LVL_MAJOR, LVL_VERB};
use lamplighter_config::modules::{str2debuglevel, GlobalConfig};
use lamplighter_config::policies::glib;
use lamplighter_listmgr::attrset::{stat2attrs, AttrSet};
use lamplighter_listmgr::filter::{self, Cmp, FValue, Filter};
use lamplighter_listmgr::fsinfo::{EntryId, FsInfo};
use lamplighter_listmgr::get::{self, Wagon};
use lamplighter_listmgr::lmgr::{check_last_fs, Lmgr};
use lamplighter_listmgr::matching::{entry_matches, Match, MatchCtx};
use lamplighter_listmgr::schema::Schema;
use lamplighter_tools::exec::{execute_shell_command, subst_shell_params, SubstCtx};
use lamplighter_tools::{self as tools, class_format, eprint, lmgr_err2str, lstat, mode_string, pad, scan_sfid,
                        status_format, strerror, Getopt, Out, NO_ARG, OPT_ARG, REQ_ARG};

pub(crate) const FIND_TAG: &str = "find";

const TYPE_HELP: &str = "'f' (file), 'd' (dir), 'l' (symlink), 'b' (block), 'c' (char), 'p' (named pipe/FIFO), 's' (socket)";
const SIZE_HELP: &str = "[-|+]<val>[K|M|G|T]";
const TIME_HELP: &str = "[-|+]<val>[s|m|h|d|y] (s: sec, m: min, h: hour, d:day, y:year. default unit is days)";

const LSSTATUS_OPT: i32 = 260;
const PRINTF_OPT: i32 = 261;
const LSCLASS_OPT: i32 = 262;
const ESCAPED_OPT: i32 = 263;
const INAME_OPT: i32 = 264;
const PRINT0_OPT: i32 = 265;
const NLINK_OPT: i32 = 266;
const PRINT_OPT: i32 = 267;

const LS_DISPLAY_MASK: u32 = mask(ATTR_INDEX_NLINK) | mask(ATTR_INDEX_MODE) | mask(ATTR_INDEX_UID) | mask(ATTR_INDEX_GID)
    | mask(ATTR_INDEX_SIZE) | mask(ATTR_INDEX_LAST_MOD) | mask(ATTR_INDEX_LINK);
const LSCLASS_DISPLAY_MASK: u32 = mask(ATTR_INDEX_SIZE) | mask(ATTR_INDEX_FILECLASS);
const LSSTATUS_DISPLAY_MASK: u32 = mask(ATTR_INDEX_SIZE);
const LSOST_DISPLAY_MASK: u32 = mask(ATTR_INDEX_SIZE) | mask(ATTR_INDEX_STRIPE_ITEMS);

/// _LUSTRE: -ost, -pool, -projid, -lsost, %Ro and %Rp
pub(crate) const LUSTRE: bool = lamplighter_listmgr::LUSTRE;

/// lmgr_range2list: "2" or "3,5-8,10-12" (unsigned integers)
fn range2list(set: &[u8]) -> Option<Vec<u32>> {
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

/// type2char
pub(crate) fn type2char(t: &[u8]) -> &'static str {
    let eq = |s: &str| lamplighter_config::cvt::eq_nocase(t, s.as_bytes());
    if eq("dir") {
        "dir"
    } else if eq("file") {
        "file"
    } else if eq("symlink") {
        "link"
    } else if eq("chr") {
        "char"
    } else if eq("blk") {
        "blk"
    } else if eq("fifo") {
        "fifo"
    } else if eq("sock") {
        "sock"
    } else {
        "?"
    }
}

/// type2onechar
pub(crate) fn type2onechar(t: &[u8]) -> u8 {
    match type2char(t) {
        "dir" => b'd',
        "file" => b'f',
        "link" => b'l',
        "char" => b'c',
        "blk" => b'b',
        "fifo" => b'p',
        "sock" => b's',
        _ => b'?',
    }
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

/// prefix2comp: the comparison a '+' or '-' prefix means, and the rest
fn prefix2comp(s: &[u8], neg: bool) -> (Comp, &[u8]) {
    match s.first() {
        Some(b'+') => (if neg { Comp::LsThanEq } else { Comp::GrThan }, &s[1..]),
        Some(b'-') => (if neg { Comp::GrThanEq } else { Comp::LsThan }, &s[1..]),
        _ => (if neg { Comp::Diff } else { Comp::Equal }, s),
    }
}

/// sscanf(s, "%lu%s"): the count of items, the number and the suffix
fn scan_val_suffix(s: &[u8]) -> (i32, u64, Vec<u8>) {
    let c = std::ffi::CString::new(lamplighter_config::cstr(s)).expect("cut at NUL");
    let mut v: u64 = 0;
    let mut suffix = vec![0u8; s.len() + 1];
    // SAFETY: the suffix buffer is longer than the input.
    let n = unsafe {
        libc::sscanf(c.as_ptr(), b"%lu%s\0".as_ptr() as *const libc::c_char, &mut v as *mut u64,
                     suffix.as_mut_ptr() as *mut libc::c_char)
    };
    let suffix = lamplighter_config::cstr(&suffix).to_vec();
    (n, v, suffix)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Bulk {
    Unspec,
    ForceNobulk,
}

/// struct find_opt
struct Opts {
    user: Option<Vec<u8>>,
    group: Option<Vec<u8>>,
    type_: Option<&'static str>,
    sz: Option<(Comp, u64)>,
    name: Option<Vec<u8>>,
    class: Option<Vec<u8>>,
    lsstatus_name: Option<Vec<u8>>,
    /// -status name and value
    status: Option<(Vec<u8>, Vec<u8>)>,
    crt: Option<(Comp, i64)>,
    chg: Option<(Comp, i64)>,
    modt: Option<(Comp, i64)>,
    acc: Option<(Comp, i64)>,
    nlink: Option<(Comp, u32)>,
    /// Lustre: -ost, -pool, -projid
    ost_set: Option<Vec<u32>>,
    pool: Option<Vec<u8>>,
    projid: Option<i32>,
    projidneg: bool,
    lsost: bool,
    exec_cmd: Option<Vec<Vec<u8>>>,
    bulk: Bulk,
    ls: bool,
    lsclass: bool,
    lsstatus: bool,
    print: bool,
    printf: bool,
    escaped: bool,
    statusneg: bool,
    userneg: bool,
    groupneg: bool,
    nameneg: bool,
    classneg: bool,
    iname: bool,
    no_dir: bool,
    dir_only: bool,
}

/// Everything but the database connection and the schema (which the
/// directory walk lends to the callback).
struct State<'r> {
    o: Opts,
    log: LogState,
    g: GlobalConfig,
    fs: FsInfo,
    reg: &'r lamplighter_config::smi::Registry,
    config: Vec<u8>,
    numbers: bool,
    /// the status manager of -lsstatus=<name>
    smi: Option<u32>,
    /// the status manager and value of -status
    filter_smi: Option<u32>,
    disp_mask: AttrMask,
    query_mask: AttrMask,
    entry_filter: Filter,
    expr: Option<Node>,
    chunks: Vec<printf::Chunk>,
}

/// A path for display: printf("%s", NULL) prints "(null)"
fn shown(p: Option<&[u8]>) -> &[u8] {
    p.unwrap_or(b"(null)")
}

impl State<'_> {
    fn display(&self, level: i32, msg: &[u8]) {
        logs::display(&self.log, level, FIND_TAG, msg);
    }

    fn mask(&self) -> AttrMask {
        self.disp_mask.or(&self.query_mask)
    }

    fn matches(&self, id: &EntryId, a: &AttrSet) -> bool {
        match &self.expr {
            None => true,
            Some(e) => {
                let ctx = MatchCtx { log: &self.log, uid_gid_as_numbers: self.numbers, smi: self.filter_smi };
                entry_matches(&ctx, id, a, e) == Match::Match
            }
        }
    }

    fn is_dir(a: &AttrSet) -> bool {
        a.has(ATTR_INDEX_TYPE) && lamplighter_config::cvt::eq_nocase(&a.type_, b"dir")
    }

    /// mkfilters: the database filter and the expression entries must
    /// match. As in C, a second call appends the conditions again.
    fn mkfilters(&mut self, schema: &Schema, exclude_dirs: bool) {
        self.entry_filter = Filter::default();
        let numbers = self.numbers;
        let add = |expr: &mut Option<Node>, crit: Crit, op: Comp, val: Value, flags: i32| {
            let c = Node::Condition(Box::new(Triplet { flags, crit, attr_name: Vec::new(), op, val }));
            *expr = Some(match expr.take() {
                None => c,
                Some(prev) => Node::Binary(BoolOp::And, Box::new(prev), Box::new(c)),
            });
        };
        let o = &self.o;
        let mut expr = self.expr.take();
        let mut q = self.query_mask;
        for (who, neg, crit, idx) in [(&o.user, o.userneg, Crit::Owner, ATTR_INDEX_UID),
                                      (&o.group, o.groupneg, Crit::Group, ATTR_INDEX_GID)] {
            if let Some(v) = who {
                let (op, val) = if numbers {
                    (if neg { Comp::Diff } else { Comp::Equal }, Value::Int(lamplighter_config::cvt::str2int_atoi(v) as u32))
                } else {
                    (if neg { Comp::Unlike } else { Comp::Like }, Value::Str(v.clone()))
                };
                add(&mut expr, crit, op, val, 0);
                q.std |= mask(idx);
            }
        }
        if let Some(n) = &o.name {
            let flags = if o.iname { CMP_FLG_INSENSITIVE } else { 0 };
            add(&mut expr, Crit::Name, if o.nameneg { Comp::Unlike } else { Comp::Like }, Value::Str(n.clone()), flags);
            q.std |= mask(ATTR_INDEX_NAME);
        }
        if let Some((c, v)) = o.sz {
            add(&mut expr, Crit::Size, c, Value::Size(v), 0);
            q.std |= mask(ATTR_INDEX_SIZE);
        }
        if let Some((c, v)) = o.nlink {
            add(&mut expr, Crit::Nlink, c, Value::Int(v), 0);
            q.std |= mask(ATTR_INDEX_NLINK);
        }
        for (t, crit, idx) in [(o.crt, Crit::Creation, ATTR_INDEX_CREATION_TIME), (o.modt, Crit::LastMod, ATTR_INDEX_LAST_MOD),
                               (o.chg, Crit::LastMdchange, ATTR_INDEX_LAST_MDCHANGE),
                               (o.acc, Crit::LastAccess, ATTR_INDEX_LAST_ACCESS)] {
            if let Some((c, v)) = t {
                add(&mut expr, crit, c, Value::Duration(v), 0);
                q.std |= mask(idx);
            }
        }
        if let Some(cl) = &o.class {
            add(&mut expr, Crit::Fileclass, if o.classneg { Comp::Unlike } else { Comp::Like }, Value::Str(cl.clone()), 0);
            q.std |= mask(ATTR_INDEX_FILECLASS);
        }
        if let Some(p) = &o.pool {
            add(&mut expr, Crit::Pool, Comp::Like, Value::Str(p.clone()), 0);
            q.std |= mask(ATTR_INDEX_STRIPE_INFO);
        }
        if let Some(p) = o.projid {
            add(&mut expr, Crit::Projid, if o.projidneg { Comp::Diff } else { Comp::Equal }, Value::Int(p as u32), 0);
            q.std |= mask(ATTR_INDEX_PROJID);
        }
        if o.ost_set.is_some() {
            q.std |= mask(ATTR_INDEX_STRIPE_ITEMS);
        }
        if let Some((_, v)) = &o.status {
            add(&mut expr, Crit::Status, if o.statusneg { Comp::Diff } else { Comp::Equal }, Value::Str(v.clone()), 0);
            q.status |= 1 << self.filter_smi.expect("checked status manager");
        }
        self.query_mask = q;
        self.expr = expr;
        let log = self.log.clone();
        if let Some(set) = &self.o.ost_set {
            // a database filter (directories have no OSTs)
            let (c, v) = if set.len() == 1 { (Cmp::Equal, FValue::Int(set[0] as i64)) } else { (Cmp::In, FValue::List(set.clone())) };
            let _ = self.entry_filter.add(&log, ATTR_INDEX_STRIPE_ITEMS, c, v, 0);
            self.o.no_dir = true;
        }
        if let Some(t) = self.o.type_ {
            if t == "dir" {
                self.o.dir_only = true;
                if !exclude_dirs {
                    let _ = self.entry_filter.add(&log, ATTR_INDEX_TYPE, Cmp::Equal, FValue::Str(Some(b"dir".to_vec())), 0);
                }
            } else {
                self.o.no_dir = true;
                let _ = self.entry_filter.add(&log, ATTR_INDEX_TYPE, Cmp::Equal, FValue::Str(Some(t.as_bytes().to_vec())), 0);
            }
        } else if exclude_dirs {
            let _ = self.entry_filter.add(&log, ATTR_INDEX_TYPE, Cmp::NotEqual, FValue::Str(Some(b"dir".to_vec())), 0);
        }
        if let Some(e) = &self.expr {
            if let Some(s) = boolexpr::to_str(e, numbers) {
                if !s.is_empty() {
                    self.display(LVL_FULL, &cat!(b"Expression matching: ", &s[..s.len().min(4095)]));
                }
            }
            let ctx = filter::Ctx { schema, log: &log, fs_path: &self.g.fs_path, smi: self.filter_smi };
            let _ = filter::convert_boolexpr(&ctx, e, &mut self.entry_filter, 0, BoolOp::And, numbers);
        }
    }

    /// print_entry
    fn print_entry(&self, out: &mut Out, fullname: Option<&[u8]>, id: &EntryId, a: &AttrSet) {
        let mut classbuf = Vec::new();
        let mut statusbuf = Vec::new();
        if self.o.lsclass {
            let cl = if a.has(ATTR_INDEX_FILECLASS) { Some(a.fileclass.as_slice()) } else { None };
            classbuf = cat!(b" ", pad(class_format(cl), 20, true), b" ");
        }
        let status = |smi: u32| status_format(a.status_of(smi));
        let name_of = |smi: u32| self.reg.smi(smi).instance_name.clone();
        if self.o.lsstatus {
            if let Some(smi) = self.smi {
                if self.o.status.is_some() {
                    let f = self.filter_smi.expect("checked");
                    statusbuf = cat!(b" ", name_of(f), b":", status(f), b",", name_of(smi), b":", status(smi), b" ");
                } else {
                    statusbuf = cat!(b" ", pad(status(smi), 15, true), b" ");
                }
            } else {
                for i in 0..self.reg.instances.len() as u32 {
                    statusbuf.extend_from_slice(if i == 0 { b" " } else { b"," });
                    statusbuf.extend_from_slice(&cat!(name_of(i), b":", status(i)));
                }
                statusbuf.push(b' ');
            }
            statusbuf.truncate(1023);
        } else if let Some(f) = self.filter_smi {
            statusbuf = cat!(b" ", pad(status(f), 15, true), b" ");
        }
        let mut osts: Vec<u8> = Vec::new();
        if LUSTRE && self.o.lsost && a.has(ATTR_INDEX_STRIPE_ITEMS) && !a.stripe_items.is_empty() {
            osts = cat!(b"  ", lamplighter_listmgr::attrset::stripe_list(&a.stripe_items));
        }
        let type_ = if a.has(ATTR_INDEX_TYPE) { type2char(&a.type_) } else { "?" };
        if self.o.ls {
            let mode = mode_string(a.mode);
            let (uid, gid) = if self.numbers {
                (a.uid.num.to_string().into_bytes(), a.gid.num.to_string().into_bytes())
            } else {
                (lamplighter_config::cstr(&a.uid.txt).to_vec(), lamplighter_config::cstr(&a.gid.txt).to_vec())
            };
            let date = if a.has(ATTR_INDEX_LAST_MOD) { strftime_local(b"%Y/%m/%d %T\0", a.last_mod) } else { Vec::new() };
            let head = cat!(id.to_str(), b" ", pad(type_.as_bytes(), 4, true), b" ", mode, b" ",
                pad((a.nlink as u32).to_string().as_bytes(), 3, false), b"  ", pad(&uid, 10, true), b" ", pad(&gid, 10, true),
                b" ", pad(a.size.to_string().as_bytes(), 15, false), b" ", pad(&date, 20, false), b" ", statusbuf, classbuf,
                shown(fullname));
            if a.has(ATTR_INDEX_TYPE) && a.type_ == b"symlink" && a.has(ATTR_INDEX_LINK) {
                out.write(&cat!(head, b" -> ", lamplighter_config::cstr(&a.link), b"\n"));
            } else {
                out.write(&cat!(head, osts, b"\n"));
            }
        } else if self.o.lsost || self.o.lsclass || self.o.lsstatus {
            out.write(&cat!(id.to_str(), b" ", pad(type_.as_bytes(), 4, true), b" ", pad(a.size.to_string().as_bytes(), 15, false),
                b" ", statusbuf, classbuf, shown(fullname), osts, b"\n"));
        } else if self.o.print {
            match fullname {
                Some(n) => out.write(&cat!(n, b"\n")),
                None => out.write(&cat!(id.to_str(), b"\n")),
            }
        } else if self.o.printf {
            printf::print_entry(&self.chunks, fullname, id, a, self.o.escaped, self.numbers, out);
        }
        if let Some(cmd) = &self.o.exec_cmd {
            let addl: [(&[u8], Option<&[u8]>); 1] = [(b"", fullname)];
            let ctx = SubstCtx { log: &self.log, reg: self.reg, id, attrs: a, addl: &addl, fsname: &self.fs.fsname,
                                 fs_path: &self.g.fs_path, cfg_path: &self.config };
            if let Ok(c) = subst_shell_params(&ctx, cmd, "exec option") {
                execute_shell_command(&self.log, &c, out);
            }
        }
    }

    /// dircb: print the directories that match, and their children
    fn dircb(&mut self, lmgr: &mut Lmgr, schema: &Schema, out: &mut Out, ids: &[(Option<Vec<u8>>, EntryId)],
             attrs: &[AttrSet]) -> i32 {
        for ((name, id), a) in ids.iter().zip(attrs) {
            if self.matches(id, a) && !(self.o.no_dir && Self::is_dir(a)) {
                self.print_entry(out, name.as_deref(), id, a);
            }
            if !self.o.dir_only {
                // the C code builds children paths from the parent's
                let parent = Wagon { id: *id, fullname: shown(name.as_deref()).to_vec() };
                let mask = self.mask();
                let (children, chattrs) = match get::get_child(lmgr, schema, &mut self.entry_filter, &parent, mask, self.numbers) {
                    Ok(x) => x,
                    Err(rc) => {
                        self.display(LVL_MAJOR, format!("ListMgr_GetChild() failed with error {rc}").as_bytes());
                        return rc;
                    }
                };
                for (c, ca) in children.iter().zip(&chattrs) {
                    if self.matches(&c.id, ca) {
                        self.print_entry(out, Some(&c.fullname), &c.id, ca);
                    }
                }
            }
        }
        0
    }

    /// set_root_attrs: the attributes of a path from the filesystem
    fn set_root_attrs(&self, schema: &Schema, a: &mut AttrSet) {
        if !a.has(ATTR_INDEX_FULLPATH) {
            return;
        }
        let Some(st) = lstat(&a.fullpath) else { return };
        stat2attrs(&st, a, self.numbers, self.g.last_access_only_atime);
        if LUSTRE {
            let rc = lamplighter_listmgr::project_get_id(&self.log, &a.fullpath);
            if rc > 0 {
                a.projid = rc as u32;
                a.mask.set_index(ATTR_INDEX_PROJID);
            }
        }
        get::generate_target(schema, &self.log, a, &self.mask());
    }
}

/// strftime of a time, in local time
fn strftime_local(fmt: &[u8], t: u64) -> Vec<u8> {
    let tt = t as u32 as libc::time_t;
    let mut buf = [0u8; 128];
    // SAFETY: localtime_r into a local struct; strftime writes at most 128
    // bytes into buf; fmt is NUL-terminated.
    let n = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&tt, &mut tm).is_null() {
            return Vec::new();
        }
        libc::strftime(buf.as_mut_ptr() as *mut libc::c_char, buf.len(), fmt.as_ptr() as *const libc::c_char, &tm)
    };
    buf[..n].to_vec()
}

struct Find<'r> {
    lmgr: Lmgr,
    schema: Schema<'r>,
    st: State<'r>,
}

impl Find<'_> {
    /// retrieve_root_id
    fn root_id(&mut self) -> Result<EntryId, i32> {
        if let Ok(v) = self.lmgr.get_var("RootId") {
            if let Some(id) = scan_sfid(&v) {
                return Ok(id);
            }
        }
        let p = self.st.g.fs_path.clone();
        tools::path2id(&self.st.log, &self.st.fs, &p).map_err(|rc| {
            self.st.display(LVL_MAJOR, &cat!(b"Can't access filesystem's root ", p, b": ", strerror(-rc)));
            rc
        })
    }

    /// list_bulk: the whole database, in one request
    fn list_bulk(&mut self, out: &mut Out) -> i32 {
        self.st.query_mask.set_index(ATTR_INDEX_FULLPATH);
        let root_id = self.root_id().unwrap_or_default();
        let mut ra = AttrSet::default();
        ra.mask.set_index(ATTR_INDEX_FULLPATH);
        ra.fullpath = self.st.g.fs_path.clone();
        self.st.set_root_attrs(&self.schema, &mut ra);
        ra.mask.set_index(ATTR_INDEX_NAME);
        ra.name = Vec::new();
        if self.st.matches(&root_id, &ra) && !(self.st.o.no_dir && State::is_dir(&ra)) {
            self.st.print_entry(out, Some(&ra.fullpath), &root_id, &ra);
        }
        let mask = self.st.mask();
        let numbers = self.st.numbers;
        let mut it = match get::Iter::new(&mut self.lmgr, &self.schema, &mut self.st.entry_filter, mask, numbers) {
            Ok(it) => it,
            Err(_) => {
                self.st.display(LVL_MAJOR, b"ERROR: cannot retrieve entry list from database");
                return -1;
            }
        };
        while let Ok(Some((id, a))) = it.next(&mut self.lmgr, &self.schema, numbers) {
            if self.st.matches(&id, &a) {
                if !(self.st.o.no_dir && State::is_dir(&a)) {
                    self.st.print_entry(out, Some(&a.fullpath), &id, &a);
                } else if !(self.st.o.dir_only && a.has(ATTR_INDEX_TYPE)
                            && !lamplighter_config::cvt::eq_nocase(&a.type_, b"dir")) {
                    self.st.print_entry(out, Some(&a.fullpath), &id, &a);
                } else {
                    self.st.display(LVL_DEBUG, &cat!(b"Warning: returned DB entry doesn't match filter: ", a.fullpath));
                }
            }
        }
        0
    }

    /// list_contents: the trees under the arguments
    fn list_contents(&mut self, out: &mut Out, args: &[Vec<u8>]) -> i32 {
        let root_id = match self.root_id() {
            Ok(id) => id,
            Err(rc) => return rc,
        };
        let mut rc = 0;
        for arg in args {
            let (id, is_id, mut name) = match scan_sfid(arg) {
                // a FID: its path, in builds that address entries by FID
                Some(id) => match self.st.fs.fid2path(&self.st.log, &id) {
                    Some((0, path)) => (id, true, Some(path)),
                    Some((e, _)) => {
                        self.st.display(LVL_MAJOR, &cat!(b"Invalid parameter: ", arg, b": ", strerror(-e)));
                        return e;
                    }
                    None => (id, true, None),
                },
                None => match tools::path2id(&self.st.log, &self.st.fs, arg) {
                    Ok(id) => {
                        let mut a = arg.clone();
                        if a.len() > 1 && a.last() == Some(&b'/') {
                            a.pop();
                        }
                        (id, false, Some(a))
                    }
                    Err(e) => {
                        self.st.display(LVL_MAJOR, &cat!(b"Invalid parameter: ", arg, b": ", strerror(-e)));
                        return e;
                    }
                },
            };
            // the argument as given (a path without its final slash)
            let shown_arg = if is_id { arg.clone() } else { name.clone().unwrap_or_else(|| arg.clone()) };
            if self.st.o.bulk != Bulk::ForceNobulk && args.len() == 1 && id == root_id {
                self.st.display(LVL_DEBUG, b"Optimization: switching to bulk DB request mode");
                self.st.mkfilters(&self.schema, false);
                return self.list_bulk(out);
            }
            let mut a = AttrSet { mask: self.st.mask(), ..AttrSet::default() };
            let numbers = self.st.numbers;
            if get::get(&mut self.lmgr, &self.schema, &id, &mut a, numbers).is_err() {
                self.st.display(LVL_VERB, &cat!(b"Notice: no attrs in DB for ", shown_arg));
                if !is_id {
                    a.mask.set_index(ATTR_INDEX_FULLPATH);
                    a.fullpath = shown_arg.clone();
                    a.mask.set_index(ATTR_INDEX_NAME);
                    a.name = shown_arg.rsplit(|&c| c == b'/').next().unwrap_or(b"").to_vec();
                    self.st.set_root_attrs(&self.schema, &mut a);
                } else if id == root_id {
                    a.mask.set_index(ATTR_INDEX_FULLPATH);
                    a.fullpath = self.st.g.fs_path.clone();
                    self.st.set_root_attrs(&self.schema, &mut a);
                    a.mask.set_index(ATTR_INDEX_NAME);
                    a.name = Vec::new();
                }
            }
            let Find { lmgr, schema, st } = self;
            let me = [(name.take(), id)];
            st.dircb(lmgr, schema, out, &me, std::slice::from_ref(&a));
            let mask = st.mask();
            let root = Wagon { id, fullname: shown(me[0].0.as_deref()).to_vec() };
            let mut cb = |lm: &mut Lmgr, ws: &[Wagon], ats: &[AttrSet]| {
                let ids: Vec<(Option<Vec<u8>>, EntryId)> = ws.iter().map(|w| (Some(w.fullname.clone()), w.id)).collect();
                st.dircb(lm, schema, out, &ids, ats)
            };
            rc = get::scrub(lmgr, schema, std::slice::from_ref(&root), mask, numbers, &mut cb);
        }
        rc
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
    let long = [("user", REQ_ARG, b'u' as i32), ("group", REQ_ARG, b'g' as i32), ("nouser", NO_ARG, b'U' as i32),
        ("nogroup", NO_ARG, b'G' as i32), ("type", REQ_ARG, b't' as i32), ("size", REQ_ARG, b's' as i32),
        ("name", REQ_ARG, b'n' as i32), ("iname", REQ_ARG, INAME_OPT), ("links", REQ_ARG, NLINK_OPT),
        ("mtime", REQ_ARG, b'M' as i32), ("crtime", REQ_ARG, b'c' as i32), ("mmin", REQ_ARG, b'm' as i32),
        ("msec", REQ_ARG, b'z' as i32), ("atime", REQ_ARG, b'A' as i32), ("amin", REQ_ARG, b'a' as i32),
        ("ctime", REQ_ARG, b'C' as i32), ("class", REQ_ARG, b'F' as i32), ("status", REQ_ARG, b'S' as i32)];
    let lustre_long = [("ost", REQ_ARG, b'o' as i32), ("pool", REQ_ARG, b'P' as i32), ("projid", REQ_ARG, b'p' as i32),
        ("lsost", NO_ARG, b'O' as i32)];
    let rest_long = [("lsclass", NO_ARG, LSCLASS_OPT), ("lsstatus", OPT_ARG, LSSTATUS_OPT), ("ls", NO_ARG, b'l' as i32),
        ("print", NO_ARG, PRINT_OPT), ("printf", REQ_ARG, PRINTF_OPT), ("print0", NO_ARG, PRINT0_OPT),
        ("escaped", NO_ARG, ESCAPED_OPT), ("exec", REQ_ARG, b'E' as i32), ("not", NO_ARG, b'!' as i32),
        ("nobulk", NO_ARG, b'b' as i32), ("config-file", REQ_ARG, b'f' as i32), ("debug-level", REQ_ARG, b'd' as i32),
        ("help", NO_ARG, b'h' as i32), ("version", NO_ARG, b'V' as i32)];
    // (option_tab: the Lustre options of a Lustre build between -status
    // and -lsclass)
    let mut long = long.to_vec();
    if LUSTRE {
        long.extend(lustre_long);
    }
    long.extend(rest_long);
    let mut getopt = Getopt::new("lpOu:g:t:s:n:S:o:P:E:A:M:C:m:z:f:d:hV!bUGc:", &long, true);
    let help_tail = if LUSTRE { help::HELP_TAIL_LUSTRE } else { help::HELP_TAIL };
    let mut o = Opts {
        user: None, group: None, type_: None, sz: None, name: None, class: None, lsstatus_name: None, status: None,
        crt: None, chg: None, modt: None, acc: None, nlink: None, ost_set: None, pool: None, projid: None,
        projidneg: false, lsost: false, exec_cmd: None, bulk: Bulk::Unspec, ls: false,
        lsclass: false, lsstatus: false, print: true, printf: false, escaped: false, statusneg: false, userneg: false,
        groupneg: false, nameneg: false, classneg: false, iname: false, no_dir: false, dir_only: false,
    };
    let mut disp_mask = AttrMask::std(mask(ATTR_INDEX_TYPE));
    let mut config: Vec<u8> = Vec::new();
    let mut forced: Option<i32> = None;
    let mut printf_str: Vec<u8> = Vec::new();
    let mut neg = false;
    let toggle = |set: bool, name: &str| {
        if set {
            eprint(format!("warning: -{name} option already specified: will be overridden\n").as_bytes());
        }
    };
    let not_before = |neg: bool, what: &str| -> bool {
        if neg {
            eprint(format!("! (-not) unexpected before -{what} option\n").as_bytes());
        }
        neg
    };
    // set_time_filter: Err(()) after the message
    let time_filter = |s: &[u8], multiplier: u64, allow_suffix: bool, neg: bool| -> Result<(Comp, i64), ()> {
        let (comp, cur) = prefix2comp(s, neg);
        let (n, val, suffix) = scan_val_suffix(cur);
        if allow_suffix && !(1..=2).contains(&n) {
            eprint(&cat!(b"Invalid time '", s, b"' : expected time format: ", TIME_HELP, b"\n"));
            return Err(());
        } else if !allow_suffix && n != 1 {
            eprint(&cat!(b"Invalid value '", s, b"' : [+|-]<integer> expected\n"));
            return Err(());
        }
        if n == 1 || suffix.is_empty() {
            let m = if multiplier != 0 { multiplier } else { 86400 };
            return Ok((comp, val.wrapping_mul(m) as i64));
        }
        let v = match suffix[0] {
            b's' => val,
            b'm' => val.wrapping_mul(60),
            b'h' => val.wrapping_mul(3600),
            b'd' => val.wrapping_mul(86400),
            b'y' => val.wrapping_mul(31557600),
            _ => {
                eprint(&cat!(b"Invalid suffix for time: '", s, b"'. Expected time format: ", TIME_HELP, b"\n"));
                return Err(());
            }
        };
        Ok((comp, v as i64))
    };
    while let Some((c, optarg)) = getopt.next() {
        let arg = || optarg.clone().unwrap_or_default();
        match c {
            0x21 => neg = true, // '!'
            c if c == b'u' as i32 || c == b'U' as i32 => {
                toggle(o.user.is_some(), "user");
                o.user = Some(if c == b'u' as i32 { arg() } else { b"[0-9]*".to_vec() });
                o.userneg = neg;
                neg = false;
            }
            c if c == b'g' as i32 || c == b'G' as i32 => {
                toggle(o.group.is_some(), "group");
                o.group = Some(if c == b'g' as i32 { arg() } else { b"[0-9]*".to_vec() });
                o.groupneg = neg;
                neg = false;
            }
            c if c == b'n' as i32 || c == INAME_OPT => {
                toggle(o.name.is_some(), "name");
                o.name = Some(arg());
                o.nameneg = neg;
                if c == INAME_OPT {
                    o.iname = true;
                }
                neg = false;
            }
            NLINK_OPT => {
                toggle(o.nlink.is_some(), "nlink");
                let a = arg();
                let (comp, rest) = prefix2comp(&a, neg);
                let v = lamplighter_config::cvt::str2int(rest) as u32;
                if v == u32::MAX {
                    eprint(&cat!(b"invalid links value '", rest, b"': integer expected\n"));
                    return 1;
                }
                o.nlink = Some((comp, v));
                neg = false;
            }
            c if c == b'F' as i32 => {
                toggle(o.class.is_some(), "class");
                o.class = Some(arg());
                o.classneg = neg;
                neg = false;
            }
            c if LUSTRE && c == b'o' as i32 => {
                toggle(o.ost_set.is_some(), "ost");
                let a = arg();
                match range2list(&a) {
                    Some(set) => o.ost_set = Some(set),
                    None => {
                        eprint(&cat!(b"invalid value '", a,
                            b"' for -ost: unsigned integer or set expected (e.g. 2 or 3,5-8,10-12)\n"));
                        return 1;
                    }
                }
                if neg {
                    eprint(b"! () is not supported for ost criteria\n");
                    return 1;
                }
            }
            c if LUSTRE && c == b'P' as i32 => {
                toggle(o.pool.is_some(), "pool");
                o.pool = Some(arg());
            }
            c if LUSTRE && c == b'p' as i32 => {
                toggle(o.projid.is_some(), "projid");
                o.projid = Some(lamplighter_config::cvt::str2int_atoi(&arg()));
                o.projidneg = neg;
                neg = false;
            }
            c if LUSTRE && c == b'O' as i32 => {
                o.lsost = true;
                o.print = false;
                disp_mask = disp_mask.or(&AttrMask::std(LSOST_DISPLAY_MASK));
                if not_before(neg, "lsost") {
                    return 1;
                }
            }
            LSCLASS_OPT => {
                o.lsclass = true;
                o.print = false;
                disp_mask = disp_mask.or(&AttrMask::std(LSCLASS_DISPLAY_MASK));
                if not_before(neg, "lsclass") {
                    return 1;
                }
            }
            LSSTATUS_OPT => {
                o.lsstatus = true;
                o.print = false;
                o.lsstatus_name = optarg.clone();
                disp_mask = disp_mask.or(&AttrMask::std(LSSTATUS_DISPLAY_MASK));
                if not_before(neg, "lsstatus") {
                    return 1;
                }
            }
            c if c == b't' as i32 => {
                toggle(o.type_.is_some(), "type");
                let a = arg();
                o.type_ = opt2type(&a);
                if o.type_.is_none() {
                    eprint(&cat!(b"invalid type '", a, b"': expected types: ", TYPE_HELP, b".\n"));
                    return 1;
                }
                if neg {
                    eprint(b"! (-not) is not supported for type criteria\n");
                    return 1;
                }
            }
            c if c == b's' as i32 => {
                toggle(o.sz.is_some(), "size");
                let a = arg();
                let (comp, cur) = prefix2comp(&a, neg);
                let (n, val, suffix) = scan_val_suffix(cur);
                if !(1..=2).contains(&n) {
                    eprint(&cat!(b"Invalid size '", a, b"' : expected size format: ", SIZE_HELP, b"\n"));
                    return 1;
                }
                let v = if n == 1 || suffix.is_empty() {
                    val
                } else {
                    let k: u64 = 1024;
                    match suffix[0] {
                        b'k' | b'K' => val.wrapping_mul(k),
                        b'm' | b'M' => val.wrapping_mul(k * k),
                        b'g' | b'G' => val.wrapping_mul(k * k * k),
                        b't' | b'T' => val.wrapping_mul(k * k * k * k),
                        b'p' | b'P' => val.wrapping_mul(k * k * k * k * k),
                        _ => {
                            eprint(&cat!(b"Invalid suffix for size: '", a, b"'. Expected size format: ", SIZE_HELP, b"\n"));
                            return 1;
                        }
                    }
                };
                o.sz = Some((comp, v));
                neg = false;
            }
            c if c == b'A' as i32 || c == b'a' as i32 => {
                toggle(o.acc.is_some(), "atime/amin");
                let m = if c == b'A' as i32 { 0 } else { 60 };
                match time_filter(&arg(), m, true, neg) {
                    Ok(t) => o.acc = Some(t),
                    Err(()) => return 1,
                }
                neg = false;
            }
            c if c == b'c' as i32 => {
                toggle(o.crt.is_some(), "crtime");
                match time_filter(&arg(), 0, true, neg) {
                    Ok(t) => o.crt = Some(t),
                    Err(()) => return 1,
                }
                neg = false;
            }
            c if c == b'C' as i32 => {
                toggle(o.chg.is_some(), "ctime");
                match time_filter(&arg(), 0, true, neg) {
                    Ok(t) => o.chg = Some(t),
                    Err(()) => return 1,
                }
                neg = false;
            }
            c if c == b'M' as i32 || c == b'm' as i32 || c == b'z' as i32 => {
                toggle(o.modt.is_some(), "mtime/mmin/msec");
                let (m, suffix) = if c == b'M' as i32 { (0, true) } else if c == b'm' as i32 { (60, false) } else { (1, false) };
                match time_filter(&arg(), m, suffix, neg) {
                    Ok(t) => o.modt = Some(t),
                    Err(()) => return 1,
                }
                neg = false;
            }
            c if c == b'S' as i32 => {
                toggle(o.status.is_some(), "status");
                match tools::parse_status_arg("-status", optarg.as_deref(), true) {
                    Ok((n, v)) => o.status = Some((n, v.unwrap_or_default())),
                    Err(rc) => return rc,
                }
                o.statusneg = neg;
                neg = false;
            }
            c if c == b'l' as i32 => {
                o.ls = true;
                o.print = false;
                disp_mask = disp_mask.or(&AttrMask::std(LS_DISPLAY_MASK));
                if not_before(neg, "ls") {
                    return 1;
                }
            }
            PRINT_OPT => {
                o.print = true;
                disp_mask = disp_mask.or(&AttrMask::std(LS_DISPLAY_MASK));
                if not_before(neg, "ls") {
                    return 1;
                }
            }
            PRINTF_OPT | PRINT0_OPT => {
                o.print = false;
                o.printf = true;
                printf_str = if c == PRINTF_OPT { arg() } else { b"%p\\0".to_vec() };
                if not_before(neg, if c == PRINTF_OPT { "printf" } else { "print0" }) {
                    return 1;
                }
            }
            ESCAPED_OPT => o.escaped = true,
            c if c == b'E' as i32 => {
                toggle(o.exec_cmd.is_some(), "exec");
                let a = arg();
                match glib::shell_parse_argv(&a) {
                    Ok(v) => o.exec_cmd = Some(v),
                    Err(m) => {
                        eprint(&cat!(b"Could not parse command ", a, b": ", m, b"\n"));
                        return 1;
                    }
                }
                o.print = false;
            }
            c if c == b'f' as i32 => {
                let a = arg();
                config = a[..a.len().min(1023)].to_vec();
                if not_before(neg, "f") {
                    return 1;
                }
            }
            c if c == b'd' as i32 => {
                let a = arg();
                let l = str2debuglevel(&a);
                if l == -1 {
                    eprint(&cat!(b"Unsupported log level '", a, b"'. CRIT, MAJOR, EVENT, VERB, DEBUG or FULL expected.\n"));
                    return 1;
                }
                if not_before(neg, "d") {
                    return 1;
                }
                forced = Some(l);
            }
            c if c == b'b' as i32 => o.bulk = Bulk::ForceNobulk,
            c if c == b'h' as i32 => {
                out.write(&cat!(help::HELP_HEAD, bin, help_tail));
                return 0;
            }
            c if c == b'V' as i32 => {
                out.write(lamplighter_common::build::version_banner(Some("'find' command")).as_bytes());
                return 0;
            }
            _ => {
                out.write(&cat!(help::HELP_HEAD, bin, help_tail));
                return 1;
            }
        }
    }
    let rest = getopt.rest();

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
    let loaded = match load_with(&config, ALWAYS, &LoadOptions { forced_level: forced, lenient: true }) {
        Ok(l) => l,
        Err(e) => {
            eprint(&cat!(b"Error reading configuration file '", config, b"': ", e.0, b"\n"));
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
            eprint(&cat!(b"WARNING: cannot access filesystem ", g.fs_path, b" (", strerror(rc.abs()),
                b"), find output may be incomplete.\n"));
            FsInfo::default()
        }
    };
    let mut schema = Schema::new(&loaded.registry, numbers, g.lustre_projid);
    schema.fs_path = g.fs_path.clone();
    schema.root_id = fs.root_id;
    let rc = lamplighter_listmgr::init::init_report_only(&lmgr_cfg, &mut schema, &log);
    if rc != 0 {
        logs::display(&log, LVL_CRIT, FIND_TAG, format!("Error initializing list manager: {} ({rc})", lmgr_err2str(rc)).as_bytes());
        return rc;
    }
    logs::display(&log, LVL_DEBUG, FIND_TAG, b"ListManager successfully initialized");
    if check_last_fs(&lmgr_cfg, &g, &fs, &log) != 0 {
        return 1;
    }
    let lmgr = match Lmgr::init_access(&lmgr_cfg, &log) {
        Ok(l) => l,
        Err(rc) => {
            logs::display(&log, LVL_CRIT, FIND_TAG, format!("Error {rc}: cannot connect to database").as_bytes());
            return rc;
        }
    };

    let reg = &loaded.registry;
    let mut smi = None;
    if o.lsstatus {
        match &o.lsstatus_name {
            Some(name) => match tools::check_status_args(reg, loaded.policies.as_ref(), name, None) {
                Ok((s, _)) => {
                    smi = Some(s);
                    disp_mask.status |= 1 << s;
                }
                Err(rc) => return rc,
            },
            None => {
                let n = reg.instances.len() as u32;
                disp_mask.status |= if n == 0 { 0 } else { ((1u64 << n) - 1) as u32 };
            }
        }
    }
    let mut filter_smi = None;
    if let Some((name, value)) = &mut o.status {
        match tools::check_status_args(reg, loaded.policies.as_ref(), name, Some(value)) {
            Ok((s, v)) => {
                filter_smi = Some(s);
                disp_mask.status |= 1 << s;
                *value = v.unwrap_or_default();
            }
            Err(rc) => return rc,
        }
    }
    let mut chunks = Vec::new();
    if o.printf {
        let ctx = printf::Ctx { log: &log, reg, numbers };
        match printf::prepare(&ctx, &printf_str, &mut disp_mask) {
            Some(c) => chunks = c,
            None => return libc::EINVAL,
        }
    }

    let st = State {
        o, log, g, fs, reg, config, numbers, smi, filter_smi, disp_mask, query_mask: AttrMask::NULL,
        entry_filter: Filter::default(), expr: None, chunks,
    };
    let mut f = Find { lmgr, schema, st };
    if rest.is_empty() {
        if f.st.o.bulk != Bulk::ForceNobulk {
            f.st.display(LVL_DEBUG, b"Optimization: switching to bulk DB request mode");
            f.st.mkfilters(&f.schema, false);
            return f.list_bulk(out);
        }
        f.st.mkfilters(&f.schema, true);
        let root = vec![f.st.g.fs_path.clone()];
        f.list_contents(out, &root)
    } else {
        f.st.mkfilters(&f.schema, true);
        f.list_contents(out, &rest)
    }
}
