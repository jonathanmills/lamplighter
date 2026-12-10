// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/policies/policy_matching.c
// (entry_matches, eval_condition) (Copyright (C) CEA/DAM, CeCILL-C).

//! Matching an entry's attributes against a boolean expression
//! (entry_matches), for the conditions the read-only tools evaluate in
//! memory: those lux-du and lux-find build from their options (owner,
//! group, type, status, name, size, links, times and fileclass), and
//! depth and dircount.

use std::ffi::CString;

use lamplighter_config::boolexpr::{BoolOp, Comp, Crit, Node, Triplet, Value, CMP_FLG_INSENSITIVE};
use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_MAJOR};

use crate::attrset::{AttrSet, TYPE_DB_NAMES};
use crate::fsinfo::EntryId;
use lamplighter_config::attrs::*;

/// policy_match_t
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Match {
    Match,
    NoMatch,
    MissingAttr,
    Err,
}

fn b2m(b: bool) -> Match {
    if b { Match::Match } else { Match::NoMatch }
}

/// TestRegexp: fnmatch, case-insensitive with CMP_FLG_INSENSITIVE
fn test_regexp(pattern: &[u8], s: &[u8], flags: i32) -> bool {
    let (Ok(p), Ok(v)) = (CString::new(lamplighter_config::cstr(pattern)), CString::new(lamplighter_config::cstr(s))) else {
        return false;
    };
    let f = if flags & CMP_FLG_INSENSITIVE != 0 { libc::FNM_CASEFOLD } else { 0 };
    // SAFETY: two valid C strings.
    unsafe { libc::fnmatch(p.as_ptr(), v.as_ptr(), f) == 0 }
}

fn int_compare(log: &LogState, a: i32, op: Comp, b: i32) -> bool {
    match op {
        Comp::GrThan => a > b,
        Comp::GrThanEq => a >= b,
        Comp::LsThan => a < b,
        Comp::LsThanEq => a <= b,
        Comp::Equal => a == b,
        Comp::Diff => a != b,
        other => {
            logs::display(log, LVL_CRIT, "Policy", format!("Invalid comparator for int ({})", other as i32).as_bytes());
            false
        }
    }
}

fn size_compare(log: &LogState, a: u64, op: Comp, b: u64) -> bool {
    match op {
        Comp::GrThan => a > b,
        Comp::GrThanEq => a >= b,
        Comp::LsThan => a < b,
        Comp::LsThanEq => a <= b,
        Comp::Equal => a == b,
        Comp::Diff => a != b,
        other => {
            logs::display(log, LVL_CRIT, "Policy", format!("Invalid comparator for size ({})", other as i32).as_bytes());
            false
        }
    }
}

/// time_modifier_t: a policy run's time conditions scaled down before a
/// maintenance (policy_triggers.c, check_maintenance_mode)
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimeMod {
    pub time_factor: f64,
    pub time_min: i64,
}

/// time_modify: a duration of a time condition, with the run's modifier
pub fn time_modify(log: &LogState, orig: i64, m: Option<&TimeMod>) -> i64 {
    let Some(m) = m else { return orig };
    if orig <= m.time_min {
        return orig;
    }
    let mut newtime = (orig as f64 * m.time_factor) as i64;
    if newtime < m.time_min {
        newtime = m.time_min;
    }
    logs::display(log, lamplighter_config::logs::LVL_FULL, "Policy",
        format!("Policy modifier enabled: time condition changed: {} -> {}", orig as u32, newtime as u32).as_bytes());
    newtime
}

/// The context of a match.
#[derive(Clone, Copy)]
pub struct MatchCtx<'a> {
    pub log: &'a LogState,
    pub uid_gid_as_numbers: bool,
    pub smi: Option<u32>,
    /// _entry_matches(no_warning): no message for a missing attribute,
    /// and a missing status or status manager attribute "could match"
    pub no_warning: bool,
    /// global_config.fs_path, for relative path and tree patterns
    pub fs_path: &'a [u8],
    /// the status managers, for their attributes (SmInfo conditions)
    pub reg: Option<&'a lamplighter_config::smi::Registry>,
    /// a policy run's time modifier (None elsewhere)
    pub time_mod: Option<&'a TimeMod>,
}

fn missing(ctx: &MatchCtx, id: &EntryId, attr: &str) -> Match {
    if ctx.no_warning {
        return Match::MissingAttr;
    }
    logs::display(ctx.log, LVL_MAJOR, "Policy", format!("Missing attribute '{attr}' for evaluating boolean expression on {}",
        id.to_str()).as_bytes());
    Match::MissingAttr
}

fn str_of(v: &Value) -> &[u8] {
    match v {
        Value::Str(s) => s,
        _ => b"",
    }
}

fn int_of(v: &Value) -> i64 {
    match *v {
        Value::Int(i) => i as i64,
        Value::Size(s) => s as i64,
        Value::Duration(d) => d,
        Value::Type(t) => t as i64,
        _ => 0,
    }
}

/// regexp_flags (cmpflg2regexpflg, and REGEXP_IS_CHILD)
const REGEXP_IS_CHILD: i32 = 1 << 0;
const REGEXP_ANY_LEVEL: i32 = 1 << 1;
const REGEXP_INSENSITIVE: i32 = 1 << 2;

fn cmpflg2regexpflg(flags: i32) -> i32 {
    let mut out = 0;
    if flags & lamplighter_config::boolexpr::CMP_FLG_ANY_LEVEL != 0 {
        out |= REGEXP_ANY_LEVEL;
    }
    if flags & CMP_FLG_INSENSITIVE != 0 {
        out |= REGEXP_INSENSITIVE;
    }
    out
}

/// TestPathRegexp: a relative pattern is under fs_path (unless it starts
/// with '*' at any level); '/' must be matched explicitly unless at any
/// level.
fn test_path_regexp(ctx: &MatchCtx, regexp: &[u8], path: &[u8], flags: i32) -> bool {
    let regexp = lamplighter_config::cstr(regexp);
    let any_level = flags & REGEXP_ANY_LEVEL != 0;
    let mut f = 0;
    if flags & REGEXP_IS_CHILD != 0 {
        f |= 1 << 3; // FNM_LEADING_DIR
    }
    if flags & REGEXP_INSENSITIVE != 0 {
        f |= libc::FNM_CASEFOLD;
    }
    let mut full = regexp.to_vec();
    if regexp.first() != Some(&b'/') && !(any_level && regexp.first() == Some(&b'*')) {
        full = lamplighter_config::cat!(ctx.fs_path, b"/", regexp);
        if full.len() >= 4096 {
            logs::display(ctx.log, lamplighter_config::logs::LVL_VERB, "Policy",
                &lamplighter_config::cat!(b"Path name too long: ", ctx.fs_path, b"/", regexp, b". Try matching anyway."));
            full.truncate(4095);
        }
    }
    if !any_level {
        f |= libc::FNM_PATHNAME;
    }
    let (Ok(p), Ok(v)) = (CString::new(full), CString::new(lamplighter_config::cstr(path))) else { return false };
    // SAFETY: two valid C strings.
    unsafe { libc::fnmatch(p.as_ptr(), v.as_ptr(), f) == 0 }
}

/// ExtractParentDir: dirname(3) of a path (in a RBH_PATH_MAX buffer)
fn parent_dir(path: &[u8]) -> Vec<u8> {
    let mut b = lamplighter_config::cstr(path).to_vec();
    b.truncate(4095);
    while b.len() > 1 && b.last() == Some(&b'/') {
        b.pop();
    }
    match b.iter().rposition(|&c| c == b'/') {
        None => b".".to_vec(),
        Some(0) => b"/".to_vec(),
        Some(i) => {
            let mut d = b[..i].to_vec();
            while d.len() > 1 && d.last() == Some(&b'/') {
                d.pop();
            }
            d
        }
    }
}

/// time(NULL) - attr, compared as C ints with the duration (modified by
/// the run's time modifier)
fn time_compare(ctx: &MatchCtx, v: u64, t: &Triplet) -> bool {
    // SAFETY: time(NULL)
    let now = unsafe { libc::time(std::ptr::null_mut()) } as i64;
    let dur = time_modify(ctx.log, int_of(&t.val), ctx.time_mod);
    int_compare(ctx.log, now.wrapping_sub(v as u32 as i64) as i32, t.op, dur as i32)
}

/// lgetxattr on the entry's path: the value, "" when absent, or None on
/// an error (logged)
fn get_xattr(ctx: &MatchCtx, path: &[u8], name: &[u8]) -> Option<Vec<u8>> {
    let (Ok(p), Ok(n)) = (CString::new(lamplighter_config::cstr(path)), CString::new(lamplighter_config::cstr(name))) else {
        return None;
    };
    let mut buf = vec![0u8; 1024];
    // SAFETY: valid C strings and a 1024-byte buffer.
    let rc = unsafe { libc::lgetxattr(p.as_ptr(), n.as_ptr(), buf.as_mut_ptr() as *mut libc::c_void, 1024) };
    if rc < 0 {
        let e = std::io::Error::last_os_error();
        let errno = e.raw_os_error().unwrap_or(0);
        if errno == libc::ENODATA || errno == libc::ENOENT {
            return Some(Vec::new());
        }
        if errno == libc::ENOTSUP {
            logs::display(ctx.log, LVL_CRIT, "Policy", &lamplighter_config::cat!(b"Error: condition on extended attribute \
                whereas this feature is not supported by the filesystem, or xattr name '", name, b"' is invalid)"));
        } else {
            logs::display(ctx.log, LVL_CRIT, "Policy", &lamplighter_config::cat!(b"Error getting xattr '", name, b"' on '", path,
                b"' : ", crate::fsinfo::strerror(errno).as_bytes()));
        }
        return None;
    }
    buf.truncate(rc as usize);
    Some(lamplighter_config::cstr(&buf).to_vec())
}

/// compare_generic: a status manager attribute (None: not set)
fn compare_generic(ctx: &MatchCtx, def: &lamplighter_config::smi::InfoDef, t: &Triplet, val: Option<&[u8]>) -> Match {
    use lamplighter_config::smi::{CritType, DbType};
    let eq_like = matches!(t.op, Comp::Equal | Comp::Like);
    let num = |v: &[u8]| -> i64 {
        let s = String::from_utf8_lossy(lamplighter_config::cstr(v));
        let s = s.trim();
        s.parse::<i64>().or_else(|_| s.parse::<u64>().map(|u| u as i64)).unwrap_or(0)
    };
    let incompatible = |what: &str| {
        logs::display(ctx.log, LVL_MAJOR, "Policy",
            format!("Criteria type of '{}' is incompatible with DB type {what}", def.user_name).as_bytes());
        Match::Err
    };
    match def.db_type {
        DbType::Text => {
            if def.crit_type != CritType::String {
                return incompatible("TEXT");
            }
            let rc = match val {
                None => str_of(&t.val).is_empty(),
                Some(v) => test_regexp(str_of(&t.val), v, 0),
            };
            b2m(if eq_like { rc } else { !rc })
        }
        DbType::Int | DbType::Uint => {
            if def.crit_type == CritType::Duration {
                let v = val.map(|v| num(v) as i32).unwrap_or(0);
                let dur = int_of(&t.val);
                if v == 0 {
                    return b2m(t.op == Comp::Equal && dur == 0);
                }
                if dur == 0 && matches!(t.op, Comp::Equal | Comp::Diff) {
                    return b2m(t.op == Comp::Diff);
                }
                // SAFETY: time(NULL)
                let now = unsafe { libc::time(std::ptr::null_mut()) } as i64;
                let dur = time_modify(ctx.log, dur, ctx.time_mod);
                b2m(int_compare(ctx.log, now.wrapping_sub(v as i64) as i32, t.op, dur as i32))
            } else if def.crit_type == CritType::Int {
                let Some(v) = val else { return Match::MissingAttr };
                b2m(int_compare(ctx.log, num(v) as i32, t.op, int_of(&t.val) as i32))
            } else {
                incompatible("INT/UINT")
            }
        }
        DbType::Bigint | DbType::Biguint => {
            let Some(v) = val else { return Match::MissingAttr };
            if def.crit_type != CritType::Int64 {
                return incompatible("BIGINT/BIGUINT");
            }
            b2m(size_compare(ctx.log, num(v) as u64, t.op, int_of(&t.val) as u64))
        }
        DbType::EnumFtype => {
            let Some(v) = val else { return Match::MissingAttr };
            if def.crit_type != CritType::Type {
                return incompatible("ENUM_FTYPE");
            }
            let ty = int_of(&t.val) as usize;
            if ty == 0 || ty >= TYPE_DB_NAMES.len() {
                return Match::Err;
            }
            let rc = lamplighter_config::cstr(v) == TYPE_DB_NAMES[ty].as_bytes();
            b2m(if t.op == Comp::Equal { rc } else { !rc })
        }
        DbType::Bool => {
            let Some(v) = val else { return Match::MissingAttr };
            if def.crit_type != CritType::Bool {
                return incompatible("BOOL");
            }
            let rc = (num(v) != 0) == (int_of(&t.val) != 0);
            b2m(if t.op == Comp::Equal { rc } else { !rc })
        }
        DbType::Short | DbType::Ushort => {
            logs::display(ctx.log, LVL_MAJOR, "Policy", b"Criteria type non supported: SHORT");
            Match::Err
        }
        DbType::Id => {
            logs::display(ctx.log, LVL_MAJOR, "Policy", b"Criteria type non supported: ID");
            Match::Err
        }
        DbType::StripeInfo | DbType::StripeItems => {
            logs::display(ctx.log, LVL_MAJOR, "Policy", b"Criteria type non supported: STRIPE_INFO/STRIPE_ITEMS");
            Match::Err
        }
        DbType::UidGid => {
            logs::display(ctx.log, LVL_MAJOR, "Policy", b"Unexpected criteria type in compare_generic()");
            Match::Err
        }
    }
}

/// eval_condition
fn eval(ctx: &MatchCtx, id: &EntryId, a: &AttrSet, t: &Triplet) -> Match {
    let eq_like = matches!(t.op, Comp::Equal | Comp::Like);
    match t.crit {
        Crit::Tree => {
            if !a.has(ATTR_INDEX_FULLPATH) {
                return missing(ctx, id, "fullpath");
            }
            let f = cmpflg2regexpflg(t.flags);
            let rep = parent_dir(&a.fullpath);
            let mut rc = test_path_regexp(ctx, str_of(&t.val), &rep, REGEXP_IS_CHILD | f);
            if !rc {
                // try matching the root
                rc = test_path_regexp(ctx, str_of(&t.val), &a.fullpath, f);
            }
            b2m(if eq_like { rc } else { !rc })
        }
        Crit::Path => {
            if !a.has(ATTR_INDEX_FULLPATH) {
                return missing(ctx, id, "fullpath");
            }
            let rc = test_path_regexp(ctx, str_of(&t.val), &a.fullpath, cmpflg2regexpflg(t.flags));
            b2m(if eq_like { rc } else { !rc })
        }
        Crit::RmTime => {
            let deleted = ctx.smi.zip(ctx.reg).map_or(false, |(i, r)| r.smi(i).sm.flags & lamplighter_config::smi::SM_DELETED != 0);
            if !deleted {
                logs::display(ctx.log, LVL_CRIT, "Policy", b"rm_time condition out of a 'remove' policy");
                return Match::Err;
            }
            if !a.has(ATTR_INDEX_RM_TIME) {
                return missing(ctx, id, "rm_time");
            }
            b2m(time_compare(ctx, a.rm_time as u64, t))
        }
        Crit::Xattr => {
            if !a.has(ATTR_INDEX_FULLPATH) {
                return missing(ctx, id, "fullpath");
            }
            let Some(v) = get_xattr(ctx, &a.fullpath, &t.attr_name) else { return Match::Err };
            let rc = test_regexp(str_of(&t.val), &v, t.flags);
            b2m(if eq_like { rc } else { !rc })
        }
        Crit::SmInfo => {
            use lamplighter_config::smi::SmAttr;
            let Some(reg) = ctx.reg else { return Match::Err };
            let Some(attr) = reg.attr_get(ctx.log, ctx.smi, &t.attr_name) else { return Match::Err };
            let (def, val): (&lamplighter_config::smi::InfoDef, Option<Vec<u8>>) = match attr {
                SmAttr::Status { smi } => (&STATUS_DEF, a.status_of(smi).map(|v| v.to_vec())),
                SmAttr::Info { def, index, .. } => (def, a.sm_info_of(index).map(|v| v.to_vec())),
            };
            if val.is_none() && ctx.no_warning {
                return Match::MissingAttr;
            }
            let rc = compare_generic(ctx, def, t, val.as_deref());
            if val.is_none() && rc == Match::MissingAttr {
                // (the no_warning case returned above)
                logs::display(ctx.log, lamplighter_config::logs::LVL_EVENT, "Policy", &lamplighter_config::cat!(
                    b"Missing attribute '", t.attr_name, format!("' for evaluating boolean expression on {}", id.to_str()).as_bytes()));
                return Match::MissingAttr;
            }
            rc
        }
        Crit::Name | Crit::Iname => {
            if !a.has(ATTR_INDEX_NAME) {
                return missing(ctx, id, "name");
            }
            let rc = test_regexp(str_of(&t.val), &a.name, t.flags);
            b2m(if eq_like { rc } else { !rc })
        }
        Crit::Type => {
            if !a.has(ATTR_INDEX_TYPE) {
                return missing(ctx, id, "type");
            }
            let ty = int_of(&t.val) as usize;
            if ty == 0 || ty >= TYPE_DB_NAMES.len() {
                return Match::Err;
            }
            let rc = a.type_ == TYPE_DB_NAMES[ty].as_bytes();
            b2m(if t.op == Comp::Equal { rc } else { !rc })
        }
        Crit::Owner | Crit::Group => {
            let (idx, name, o) = if t.crit == Crit::Owner { (ATTR_INDEX_UID, "uid", &a.uid) } else { (ATTR_INDEX_GID, "gid", &a.gid) };
            if !a.has(idx) {
                return missing(ctx, id, name);
            }
            if ctx.uid_gid_as_numbers {
                return b2m(int_compare(ctx.log, o.num, t.op, int_of(&t.val) as u32 as i32));
            }
            let rc = test_regexp(str_of(&t.val), &o.txt, t.flags);
            b2m(if eq_like { rc } else { !rc })
        }
        Crit::Size => {
            if !a.has(ATTR_INDEX_SIZE) {
                return missing(ctx, id, "size");
            }
            b2m(size_compare(ctx.log, a.size, t.op, int_of(&t.val) as u64))
        }
        Crit::Status => {
            let smi = ctx.smi.expect("status criteria with no status manager in the context");
            let rc = match a.status_of(smi) {
                None => str_of(&t.val).is_empty(),
                Some(s) => str_of(&t.val) == lamplighter_config::cstr(s),
            };
            // tolerant mode: an unset status that does not match "could"
            if !rc && ctx.no_warning && a.status_of(smi).is_none() {
                return Match::MissingAttr;
            }
            b2m(if t.op == Comp::Equal { rc } else { !rc })
        }
        Crit::Dircount if a.has(ATTR_INDEX_TYPE) && a.type_ != b"dir" => Match::NoMatch,
        Crit::Depth | Crit::Dircount | Crit::Nlink => {
            let (idx, name, v) = match t.crit {
                Crit::Depth => (ATTR_INDEX_DEPTH, "depth", a.depth as i32),
                Crit::Dircount => (ATTR_INDEX_DIRCOUNT, "dircount", a.dircount as i32),
                _ => (ATTR_INDEX_NLINK, "nlink", a.nlink as i32),
            };
            if !a.has(idx) {
                return missing(ctx, id, name);
            }
            b2m(int_compare(ctx.log, v, t.op, int_of(&t.val) as i32))
        }
        Crit::LastAccess | Crit::LastMod | Crit::Creation | Crit::LastMdchange => {
            let (idx, name, v) = match t.crit {
                Crit::LastAccess => (ATTR_INDEX_LAST_ACCESS, "last_access", a.last_access),
                Crit::LastMod => (ATTR_INDEX_LAST_MOD, "last_mod", a.last_mod),
                Crit::Creation => (ATTR_INDEX_CREATION_TIME, "creation_time", a.creation_time),
                _ => (ATTR_INDEX_LAST_MDCHANGE, "last_mdchange", a.last_mdchange),
            };
            if !a.has(idx) {
                return missing(ctx, id, name);
            }
            // int_compare(time(NULL) - attr, op, duration), in C ints
            b2m(time_compare(ctx, v as u64, t))
        }
        Crit::Fileclass => {
            // match_fileclass_list: any '+'-separated class matching the pattern
            let list: &[u8] = if a.has(ATTR_INDEX_FILECLASS) { &a.fileclass } else { b"" };
            let pat = str_of(&t.val);
            let rc = list.split(|&c| c == b'+').filter(|c| !c.is_empty()).any(|c| test_regexp(pat, c, 0));
            b2m(if eq_like { rc } else { !rc })
        }
        Crit::Projid if cfg!(feature = "lustre") => {
            if !a.has(ATTR_INDEX_PROJID) {
                return missing(ctx, id, "projid");
            }
            b2m(int_compare(ctx.log, a.projid as i32, t.op, int_of(&t.val) as i32))
        }
        Crit::Pool if cfg!(feature = "lustre") => {
            // objects other than files and directories have no stripe
            // information (never match)
            if a.has(ATTR_INDEX_TYPE) && a.type_ != b"dir" && a.type_ != b"file" {
                return Match::NoMatch;
            }
            if !a.has(ATTR_INDEX_STRIPE_INFO) {
                return missing(ctx, id, "stripe_info");
            }
            let rc = test_regexp(str_of(&t.val), &a.stripe_info.pool_name, t.flags);
            b2m(if eq_like { rc } else { !rc })
        }
        Crit::Ost if cfg!(feature = "lustre") => {
            if a.has(ATTR_INDEX_TYPE) && a.type_ != b"file" {
                return Match::NoMatch;
            }
            if !a.has(ATTR_INDEX_STRIPE_ITEMS) {
                return missing(ctx, id, "stripe_items");
            }
            let found = a.stripe_items.iter().any(|s| s.ost_idx as i64 == int_of(&t.val) as u32 as i64);
            match t.op {
                Comp::Diff => b2m(!found),
                Comp::Equal => b2m(found),
                _ => Match::Err,
            }
        }
        // rm_time, status manager attributes and xattrs are not evaluated
        // by the read-only tools
        _ => Match::Err,
    }
}

/// entry_matches
pub fn entry_matches(ctx: &MatchCtx, id: &EntryId, a: &AttrSet, n: &Node) -> Match {
    match n {
        Node::Unary(op, x) => {
            if *op != BoolOp::Not {
                return Match::Err;
            }
            match entry_matches(ctx, id, a, x) {
                Match::Match => Match::NoMatch,
                Match::NoMatch => Match::Match,
                other => other,
            }
        }
        Node::Binary(op, x, y) => {
            let rc = entry_matches(ctx, id, a, x);
            if *op == BoolOp::Or && rc == Match::Match {
                return Match::Match;
            }
            if *op == BoolOp::And && rc == Match::NoMatch {
                return Match::NoMatch;
            }
            if rc != Match::Match && rc != Match::NoMatch {
                return rc;
            }
            entry_matches(ctx, id, a, y)
        }
        Node::Condition(t) => eval(ctx, id, a, t),
        Node::Constant(c) => b2m(*c),
    }
}

/// status_def: the "status" attribute, as sm_attr_get describes it
pub(crate) static STATUS_DEF: lamplighter_config::smi::InfoDef = lamplighter_config::smi::InfoDef {
    user_name: "status",
    db_name: "status",
    db_type: lamplighter_config::smi::DbType::Text,
    db_size: 0,
    crit_type: lamplighter_config::smi::CritType::String,
};

// --- fileclasses and policy scopes (policy_matching.c) ------------------------

/// match_classes: the fileclasses an entry matches (`report = yes` ones),
/// from `new` and `cached` merged, set in `new` with class_update = now.
#[allow(clippy::too_many_arguments)]
pub fn match_classes(log: &LogState, s: &crate::schema::Schema, pols: &lamplighter_config::policies::Policies,
                     fs_path: &[u8], numbers: bool, id: &EntryId, new: &mut AttrSet, cached: Option<&AttrSet>) {
    let mut merged = AttrSet::default();
    crate::attrset::merge(s, &mut merged, new, true);
    if let Some(c) = cached {
        crate::attrset::merge(s, &mut merged, c, false);
    }
    let ctx = MatchCtx { log, uid_gid_as_numbers: numbers, smi: None, no_warning: true, fs_path, reg: Some(s.reg),
                         time_mod: None };
    // the result, in a 1024-byte buffer as C builds it
    let mut out: Vec<u8> = Vec::new();
    let mut left: i64 = 1024;
    let mut ok = 0;
    for fset in &pols.filesets {
        if !fset.matchable {
            ok += 1;
            continue;
        }
        match entry_matches(&ctx, id, &merged, &fset.definition) {
            Match::Match => {
                ok += 1;
                let fid = lamplighter_config::cstr(&fset.id);
                if out.is_empty() {
                    let n = fid.len().min(left.max(0) as usize);
                    out.extend_from_slice(&fid[..n]);
                    left -= n as i64;
                } else if left > 1 {
                    out.push(b'+');
                    let n = fid.len().min((left - 1) as usize);
                    out.extend_from_slice(&fid[..n]);
                    left -= n as i64 + 1;
                }
            }
            Match::MissingAttr => logs::display(log, lamplighter_config::logs::LVL_EVENT, "Policy",
                &lamplighter_config::cat!(format!("{}: attribute is missing for checking fileset '", id.to_str()).as_bytes(),
                    fset.id, b"'")),
            Match::Err => logs::display(log, LVL_CRIT, "Policy",
                &lamplighter_config::cat!(format!("{}: an error occurred when checking fileset '", id.to_str()).as_bytes(),
                    fset.id, b"'")),
            Match::NoMatch => ok += 1,
        }
    }
    new.fileclass = out;
    if !pols.filesets.is_empty() && ok == 0 {
        crate::get::unset(&mut new.mask, ATTR_INDEX_FILECLASS);
    } else {
        // SAFETY: time(NULL)
        new.class_update = unsafe { libc::time(std::ptr::null_mut()) } as u32;
        new.mask.set_index(ATTR_INDEX_FILECLASS);
        new.mask.set_index(ATTR_INDEX_CLASS_UPDATE);
    }
}

/// add_matching_scopes_mask: the statuses of the policies whose scope
/// the entry matches (`tolerant`: or could match).
#[allow(clippy::too_many_arguments)]
pub fn add_matching_scopes_mask(log: &LogState, s: &crate::schema::Schema, pols: &lamplighter_config::policies::Policies,
                                fs_path: &[u8], numbers: bool, id: &EntryId, attrs: &AttrSet, tolerant: bool,
                                mask: &mut u32) {
    for p in &pols.policy_list {
        let Some(smi) = p.status_mgr else { continue };
        let curr = 1u32 << smi;
        if *mask & curr != 0 {
            continue;
        }
        let ctx = MatchCtx { log, uid_gid_as_numbers: numbers, smi: Some(smi), no_warning: tolerant, fs_path,
                             reg: Some(s.reg), time_mod: None };
        let m = entry_matches(&ctx, id, attrs, &p.scope);
        if log.debug_level() >= lamplighter_config::logs::LVL_FULL {
            let name = String::from_utf8_lossy(lamplighter_config::cstr(&p.name)).into_owned();
            let msg = match m {
                Match::Match => format!("entry {} matches scope for policy {name}", id.to_str()),
                Match::NoMatch => format!("entry {} doesn't match scope for policy {name}", id.to_str()),
                Match::MissingAttr => {
                    let miss = AttrMask { std: p.scope_mask.std & !attrs.mask.std,
                                          status: p.scope_mask.status & !attrs.mask.status,
                                          sm_info: p.scope_mask.sm_info & !attrs.mask.sm_info };
                    let d = |m: &AttrMask| format!("{}/{}/{}", hex(m.std as u64), hex(m.status as u64), hex(m.sm_info));
                    format!("missing attrs to determine if entry {} matches scope for policy {name}: scope_mask={}, \
                        attr_mask={}, missing={}", id.to_str(), d(&p.scope_mask), d(&attrs.mask), d(&miss))
                }
                Match::Err => format!("entry {}: error matching scope for policy {name}", id.to_str()),
            };
            logs::display(log, lamplighter_config::logs::LVL_FULL, "Policy", msg.as_bytes());
        }
        let set = if tolerant { m != Match::NoMatch } else { m == Match::Match };
        if set {
            *mask |= curr;
        }
    }
}

/// "%#X": 0 alone, 0X... otherwise
fn hex(v: u64) -> String {
    if v == 0 { "0".to_string() } else { format!("0X{v:X}") }
}

// --- a policy's rules (policy_matching.c) ---------------------------------------

/// F_ENT_ID/P_ENT_ID: the entry's id with FIDs, its quoted path without
fn ent_id(id: &EntryId, a: &AttrSet) -> Vec<u8> {
    if cfg!(feature = "lustre") {
        id.to_str().into_bytes()
    } else {
        lamplighter_config::cat!(b"'", a.fullpath, b"'")
    }
}

fn is_default(rule_id: &[u8]) -> bool {
    lamplighter_config::cstr(rule_id).eq_ignore_ascii_case(b"default")
}

/// _is_whitelisted: whether `ignore` rules or `ignore_fileclass` classes
/// (with the class that matched) exclude the entry; `ctx` has the
/// policy's status manager, no time modifier, and `no_warning`.
pub fn is_whitelisted(ctx: &MatchCtx, pols: &lamplighter_config::policies::Policies,
                      p: &lamplighter_config::policies::PolicyDescr, id: &EntryId, a: &AttrSet) -> (Match, Option<usize>) {
    let mut rc = Match::NoMatch;
    for w in &p.whitelist {
        match entry_matches(ctx, id, a, &w.expr) {
            Match::Match => return (Match::Match, None),
            Match::MissingAttr => {
                if !ctx.no_warning {
                    let mut e = lamplighter_config::boolexpr::to_str(&w.expr, ctx.uid_gid_as_numbers).unwrap_or_default();
                    e.truncate(1023);
                    logs::display(ctx.log, LVL_MAJOR, "Policy", &lamplighter_config::cat!(
                        format!("{}: attribute is missing for checking whitelist rule '", id.to_str()).as_bytes(), e, b"'"));
                }
                if rc != Match::Err {
                    rc = Match::MissingAttr;
                }
            }
            Match::Err => {
                let mut e = lamplighter_config::boolexpr::to_str(&w.expr, ctx.uid_gid_as_numbers).unwrap_or_default();
                e.truncate(1023);
                logs::display(ctx.log, LVL_CRIT, "Policy", &lamplighter_config::cat!(
                    format!("{}: an error occurred while checking this whitelist rule: ", id.to_str()).as_bytes(), e));
                rc = Match::Err;
            }
            Match::NoMatch => {}
        }
    }
    for &f in &p.ignore_list {
        match entry_matches(ctx, id, a, &pols.filesets[f].definition) {
            Match::Match => return (Match::Match, Some(f)),
            Match::MissingAttr => {
                if !ctx.no_warning {
                    logs::display(ctx.log, LVL_MAJOR, "Policy", format!(
                        "{}: attribute is missing for checking ignore_fileclass rule", id.to_str()).as_bytes());
                }
                if rc != Match::Err {
                    rc = Match::MissingAttr;
                }
            }
            Match::Err => {
                logs::display(ctx.log, LVL_CRIT, "Policy", format!(
                    "{}: an error occurred when checking ignore_fileclass rule", id.to_str()).as_bytes());
                rc = Match::Err;
            }
            Match::NoMatch => {}
        }
    }
    (rc, None)
}

/// policy_case: the first rule whose target fileclasses the entry
/// matches (with that class), else the default rule, else None; `ctx` has
/// the policy's status manager, no time modifier, warnings.
pub fn policy_case(ctx: &MatchCtx, pols: &lamplighter_config::policies::Policies,
                   p: &lamplighter_config::policies::PolicyDescr, id: &EntryId, a: &AttrSet) -> Option<(usize, Option<usize>)> {
    let mut default = None;
    for (i, r) in p.rules.iter().enumerate() {
        if is_default(&r.id) {
            default = Some(i);
            continue;
        }
        for &f in &r.targets {
            let fid = &pols.filesets[f].id;
            match entry_matches(ctx, id, a, &pols.filesets[f].definition) {
                Match::Match => {
                    logs::display(ctx.log, lamplighter_config::logs::LVL_FULL, "Policy", &lamplighter_config::cat!(
                        b"Entry ", ent_id(id, a), b" matches target file class '", fid, b"' of policy '", r.id, b"'"));
                    return Some((i, Some(f)));
                }
                Match::NoMatch => {}
                Match::MissingAttr => logs::display(ctx.log, LVL_MAJOR, "Policy", &lamplighter_config::cat!(
                    b"Attributes are missing to check if entry ", ent_id(id, a), b" matches file class '", fid,
                    b"' (in policy '", r.id, b"')")),
                Match::Err => logs::display(ctx.log, LVL_CRIT, "Policy", &lamplighter_config::cat!(
                    b"Error while checking if entry ", ent_id(id, a), b" matches file class '", fid,
                    b"' (in policy '", r.id, b"')")),
            }
        }
    }
    if let Some(d) = default {
        return Some((d, None));
    }
    logs::display(ctx.log, lamplighter_config::logs::LVL_DEBUG, "Policy", &lamplighter_config::cat!(
        b"Entry ", ent_id(id, a), b" matches no policy case: not applying ", p.name, b" policy to it."));
    None
}

/// policy_match_all: could an entry with these attributes match any rule
/// of the policy? (`ctx`: the policy's status manager and the run's time
/// modifier; no warnings)
pub fn policy_match_all(ctx: &MatchCtx, pols: &lamplighter_config::policies::Policies,
                        p: &lamplighter_config::policies::PolicyDescr, id: &EntryId, a: &AttrSet) -> Match {
    use lamplighter_config::logs::{LVL_DEBUG, LVL_FULL};
    let wctx = MatchCtx { time_mod: None, no_warning: true, ..*ctx };
    let mut could_not_match = false;
    match is_whitelisted(&wctx, pols, p, id, a).0 {
        Match::Match => return Match::NoMatch,
        Match::MissingAttr => could_not_match = true,
        Match::NoMatch => {}
        Match::Err => return Match::Err,
    }
    let ctx = MatchCtx { no_warning: true, ..*ctx };
    let mut default = None;
    for (i, r) in p.rules.iter().enumerate() {
        if is_default(&r.id) {
            default = Some(i);
            continue;
        }
        let (mut matched, mut all_no_match, mut missing_attr) = (false, !r.targets.is_empty(), false);
        for &f in &r.targets {
            let fid = &pols.filesets[f].id;
            match entry_matches(&ctx, id, a, &pols.filesets[f].definition) {
                Match::Match => {
                    logs::display(ctx.log, LVL_FULL, "Policy", &lamplighter_config::cat!(
                        b"Entry matches target file class '", fid, b"' of policy '", r.id, b"'"));
                    all_no_match = false;
                    matched = true;
                }
                Match::NoMatch => {}
                Match::MissingAttr => {
                    all_no_match = false;
                    missing_attr = true;
                    logs::display(ctx.log, LVL_FULL, "Policy", &lamplighter_config::cat!(
                        b"Attributes are missing to check if entry matches file class '", fid, b"' (in policy '",
                        r.id, b"')"));
                }
                Match::Err => {
                    logs::display(ctx.log, LVL_CRIT, "Policy", &lamplighter_config::cat!(
                        b"Error while checking if entry matches file class '", fid, b"' (in policy '", r.id, b"')"));
                    return Match::Err;
                }
            }
            if matched || missing_attr {
                break;
            }
        }
        if all_no_match {
            continue;
        }
        match entry_matches(&ctx, id, a, &r.condition) {
            Match::NoMatch => {}
            Match::Match => {
                logs::display(ctx.log, LVL_DEBUG, "Policy", &lamplighter_config::cat!(
                    b"Entry matches the condition for policy '", r.id, b"'."));
                return if missing_attr || could_not_match { Match::MissingAttr } else { Match::Match };
            }
            Match::MissingAttr => return Match::MissingAttr,
            Match::Err => {
                logs::display(ctx.log, LVL_MAJOR, "Policy", &lamplighter_config::cat!(
                    b"Error checking if entry matches the condition for policy '", r.id, b"'."));
                return Match::Err;
            }
        }
        if matched {
            return Match::NoMatch;
        }
    }
    if let Some(d) = default {
        return match entry_matches(&ctx, id, a, &p.rules[d].condition) {
            Match::NoMatch => Match::NoMatch,
            Match::Match => {
                logs::display(ctx.log, LVL_DEBUG, "Policy", b"Entry matches the condition for default policy");
                if could_not_match { Match::MissingAttr } else { Match::Match }
            }
            Match::MissingAttr => Match::MissingAttr,
            Match::Err => {
                logs::display(ctx.log, LVL_MAJOR, "Policy", b"Error checking if entry matches the condition for default");
                Match::Err
            }
        };
    }
    Match::NoMatch
}
