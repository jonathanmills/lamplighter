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

/// The context of a match.
pub struct MatchCtx<'a> {
    pub log: &'a LogState,
    pub uid_gid_as_numbers: bool,
    pub smi: Option<u32>,
}

fn missing(ctx: &MatchCtx, id: &EntryId, attr: &str) -> Match {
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

/// eval_condition
fn eval(ctx: &MatchCtx, id: &EntryId, a: &AttrSet, t: &Triplet) -> Match {
    let eq_like = matches!(t.op, Comp::Equal | Comp::Like);
    match t.crit {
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
            b2m(if t.op == Comp::Equal { rc } else { !rc })
        }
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
            // SAFETY: time(NULL)
            let now = unsafe { libc::time(std::ptr::null_mut()) } as i64;
            b2m(int_compare(ctx.log, now.wrapping_sub(v as u32 as i64) as i32, t.op, int_of(&t.val) as i32))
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
