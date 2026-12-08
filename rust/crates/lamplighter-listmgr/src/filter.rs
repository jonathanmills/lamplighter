// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/list_mgr/listmgr_filters.c, the filter
// parts of listmgr_common.c (filter2str, filter_where, filter_from,
// printdbtype, compar2str) and criteria2filter (src/policies/
// policy_matching.c) (Copyright (C) CEA/DAM, CeCILL-C).

//! Simple filters (lmgr_filter_t of type FILTER_SIMPLE): a list of
//! conditions with AND/OR and parenthesing flags, built from boolean
//! expressions, and the SQL they become.
//!
//! This covers what `lux-du` uses: conditions on standard attributes and
//! statuses, in one table at a time. Function attributes (fullpath),
//! directory attributes, stripes and status manager attributes in filters
//! come with `lux-find` (stage 3).

use lamplighter_config::attrs::*;
use lamplighter_config::boolexpr::{BoolOp, Comp, Crit, Node, Triplet, Value as CondValue, CMP_FLG_INSENSITIVE};
use lamplighter_config::cat;
use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_EVENT, LVL_FULL, LVL_MAJOR};
use lamplighter_config::smi::DbType;

use crate::fsinfo::EntryId;
use crate::mysql::Conn;
use crate::rc::*;
use crate::schema::*;
use crate::LISTMGR_TAG;

pub const FILTER_FLAG_NOT: u32 = 1 << 0;
pub const FILTER_FLAG_OR: u32 = 1 << 1;
pub const FILTER_FLAG_BEGIN: u32 = 1 << 2;
pub const FILTER_FLAG_END: u32 = 1 << 3;
pub const FILTER_FLAG_NOT_BEGIN: u32 = 1 << 4;
pub const FILTER_FLAG_NOT_END: u32 = 1 << 5;
pub const FILTER_FLAG_ALLOW_NULL: u32 = 1 << 6;
pub const FILTER_FLAG_ALLOC_STR: u32 = 1 << 7;
pub const FILTER_FLAG_BEGIN_BLOCK: u32 = 1 << 9;
pub const FILTER_FLAG_END_BLOCK: u32 = 1 << 10;

/// filter_comparator_t
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmp {
    Equal,
    NotEqual,
    LessThan,
    MoreThan,
    LessThanStrict,
    MoreThanStrict,
    Like,
    Unlike,
    Rlike,
    Ilike,
    Iunlike,
    IsNull,
    NotNull,
    In,
    NotIn,
}

/// compar2str (MySQL)
pub fn compar2str(c: Cmp) -> &'static str {
    match c {
        Cmp::Equal => "=",
        Cmp::NotEqual => "<>",
        Cmp::LessThan => "<=",
        Cmp::MoreThan => ">=",
        Cmp::LessThanStrict => "<",
        Cmp::MoreThanStrict => ">",
        Cmp::Like => " LIKE BINARY ",
        Cmp::Unlike => " NOT LIKE BINARY ",
        Cmp::Rlike => " RLIKE BINARY ",
        Cmp::Ilike => " LIKE ",
        Cmp::Iunlike => " NOT LIKE ",
        Cmp::IsNull => " IS NULL",
        Cmp::NotNull => " IS NOT NULL",
        Cmp::In => " IN ",
        Cmp::NotIn => " NOT IN ",
    }
}

/// filter_value_t (db_type_u): read as the field's type needs it
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FValue {
    Str(Option<Vec<u8>>),
    Int(i64),
    Id(EntryId),
    /// a list of unsigned integers (IN, NOT IN: OST indexes)
    List(Vec<u32>),
}

#[derive(Clone, Debug)]
pub struct FItem {
    pub flags: u32,
    pub index: u32,
    pub comp: Cmp,
    pub value: FValue,
}

/// A simple filter.
#[derive(Clone, Debug, Default)]
pub struct Filter {
    pub items: Vec<FItem>,
}

fn log(l: &LogState, level: i32, msg: &[u8]) {
    logs::display(l, level, LISTMGR_TAG, msg);
}

/// convert_regexp: shell wildcards to SQL LIKE ('[...]' -> '_', '*' ->
/// '%', '?' -> '_')
fn convert_regexp(l: &LogState, s: &[u8]) -> Result<Vec<u8>, i32> {
    let mut out = s.to_vec();
    while let Some(b) = out.iter().position(|&c| c == b'[') {
        let Some(e) = out[b..].iter().position(|&c| c == b']').map(|i| i + b) else {
            log(l, LVL_CRIT, &cat!(b"Error unmatched '[' in regexp '", s, b"'."));
            return Err(DB_INVALID_ARG);
        };
        out.drain(b + 1..=e);
        out[b] = b'_';
    }
    for c in out.iter_mut() {
        if *c == b'*' {
            *c = b'%';
        } else if *c == b'?' {
            *c = b'_';
        }
    }
    Ok(out)
}

impl Filter {
    /// lmgr_simple_filter_add
    pub fn add(&mut self, l: &LogState, index: u32, comp: Cmp, value: FValue, flags: u32) -> Result<(), i32> {
        let mut item = FItem { flags, index, comp, value };
        if matches!(comp, Cmp::Like | Cmp::Unlike | Cmp::Ilike | Cmp::Iunlike) {
            if let FValue::Str(Some(s)) = &item.value {
                item.value = FValue::Str(Some(convert_regexp(l, s)?));
            }
            item.flags |= FILTER_FLAG_ALLOC_STR;
        } else if comp == Cmp::Rlike {
            item.flags |= FILTER_FLAG_ALLOC_STR;
        }
        self.items.push(item);
        Ok(())
    }

    /// lmgr_simple_filter_add_or_replace
    pub fn add_or_replace(&mut self, l: &LogState, index: u32, comp: Cmp, value: FValue, flags: u32) -> Result<(), i32> {
        if let Some(pos) = self.items.iter().position(|i| i.index == index) {
            let syntax = self.items[pos].flags & (FILTER_FLAG_BEGIN | FILTER_FLAG_END | FILTER_FLAG_OR);
            let mut tmp = Filter::default();
            tmp.add(l, index, comp, value, flags | syntax)?;
            self.items[pos] = tmp.items.pop().expect("added");
            return Ok(());
        }
        self.add(l, index, comp, value, flags)
    }

    /// lmgr_simple_filter_add_block
    pub fn add_block(&mut self, flags: u32) {
        self.items.push(FItem { flags, index: 0, comp: Cmp::Equal, value: FValue::Int(0) });
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// What converting a condition needs from its context.
pub struct Ctx<'a, 'r> {
    pub schema: &'a Schema<'r>,
    pub log: &'a LogState,
    pub fs_path: &'a [u8],
    /// the status manager instance of the expression's policy
    pub smi: Option<u32>,
    /// a policy run's time modifier (None elsewhere)
    pub time_mod: Option<&'a crate::matching::TimeMod>,
}

/// field_type
pub fn field_type(s: &Schema, i: u32) -> DbType {
    if is_status_field(i) {
        DbType::Text
    } else if is_sm_info_field(i) {
        s.reg.attrs[(i & !ATTR_INDEX_FLG_SMINFO) as usize].def.db_type
    } else {
        FIELD_INFOS[i as usize].db_type
    }
}

/// Policy2FilterComparator
fn policy2filter(c: Comp, flags: i32) -> Option<Cmp> {
    let ins = flags & CMP_FLG_INSENSITIVE != 0;
    Some(match c {
        Comp::GrThan => Cmp::MoreThanStrict,
        Comp::GrThanEq => Cmp::MoreThan,
        Comp::LsThan => Cmp::LessThanStrict,
        Comp::LsThanEq => Cmp::LessThan,
        Comp::Equal => Cmp::Equal,
        Comp::Diff => Cmp::NotEqual,
        Comp::Like => if ins { Cmp::Ilike } else { Cmp::Like },
        Comp::Unlike => if ins { Cmp::Iunlike } else { Cmp::Unlike },
        Comp::None => return None,
    })
}

/// oppose_compare
fn oppose(c: Comp) -> Comp {
    match c {
        Comp::GrThan => Comp::LsThan,
        Comp::GrThanEq => Comp::LsThanEq,
        Comp::LsThan => Comp::GrThan,
        Comp::LsThanEq => Comp::GrThanEq,
        other => other,
    }
}

fn now() -> i64 {
    // SAFETY: time(NULL)
    unsafe { libc::time(std::ptr::null_mut()) as i64 }
}

/// criteria2filter: the filter a condition becomes, or Err(()) when it
/// cannot be one (the condition is then ignored, as 'AND TRUE').
fn criteria2filter(ctx: &Ctx, t: &Triplet, numbers: bool) -> Result<(u32, Cmp, FValue), ()> {
    let cmp = |c: Comp| policy2filter(c, t.flags).ok_or(());
    let s = |v: &CondValue| match v {
        CondValue::Str(s) => s.clone(),
        _ => Vec::new(),
    };
    let int = |v: &CondValue| match *v {
        CondValue::Int(i) => i as i64,
        CondValue::Size(x) => x as i64,
        CondValue::Duration(x) => x,
        CondValue::Type(x) => x as i64,
        _ => 0,
    };
    Ok(match t.crit {
        Crit::Tree => {
            let mut v = s(&t.val);
            if v.first() != Some(&b'/') {
                v = cat!(ctx.fs_path, b"/", v);
            }
            if !(v.len() > 1 && v.last() == Some(&b'/')) {
                v.push(b'/');
            }
            v.push(b'*');
            let ins = t.flags & CMP_FLG_INSENSITIVE != 0;
            let c = match t.op {
                Comp::Like | Comp::Equal => if ins { Cmp::Ilike } else { Cmp::Like },
                Comp::Unlike | Comp::Diff => if ins { Cmp::Iunlike } else { Cmp::Unlike },
                _ => return Err(()),
            };
            (ATTR_INDEX_FULLPATH, c, FValue::Str(Some(v)))
        }
        Crit::Path => {
            let mut v = s(&t.val);
            if v.first() != Some(&b'/') {
                v = cat!(ctx.fs_path, b"/", v);
            }
            (ATTR_INDEX_FULLPATH, cmp(t.op)?, FValue::Str(Some(v)))
        }
        Crit::Name | Crit::Iname => (ATTR_INDEX_NAME, cmp(t.op)?, FValue::Str(Some(s(&t.val)))),
        Crit::Type => {
            let ty = int(&t.val) as usize;
            let v = crate::attrset::TYPE_DB_NAMES.get(ty).filter(|_| ty > 0).map(|x| x.as_bytes().to_vec());
            (ATTR_INDEX_TYPE, cmp(t.op)?, FValue::Str(v))
        }
        Crit::Owner | Crit::Group => {
            let idx = if t.crit == Crit::Owner { ATTR_INDEX_UID } else { ATTR_INDEX_GID };
            let v = if numbers { FValue::Int(int(&t.val) as u32 as i32 as i64) } else { FValue::Str(Some(s(&t.val))) };
            (idx, cmp(t.op)?, v)
        }
        Crit::Size => (ATTR_INDEX_SIZE, cmp(t.op)?, FValue::Int(int(&t.val))),
        Crit::Depth => (ATTR_INDEX_DEPTH, cmp(t.op)?, FValue::Int(int(&t.val))),
        Crit::Dircount => (ATTR_INDEX_DIRCOUNT, cmp(t.op)?, FValue::Int(int(&t.val))),
        Crit::Nlink => (ATTR_INDEX_NLINK, cmp(t.op)?, FValue::Int(int(&t.val))),
        Crit::LastAccess | Crit::LastMod | Crit::Creation | Crit::LastMdchange => {
            let idx = match t.crit {
                Crit::LastAccess => ATTR_INDEX_LAST_ACCESS,
                Crit::LastMod => ATTR_INDEX_LAST_MOD,
                Crit::Creation => ATTR_INDEX_CREATION_TIME,
                _ => ATTR_INDEX_LAST_MDCHANGE,
            };
            let dur = crate::matching::time_modify(ctx.log, int(&t.val), ctx.time_mod);
            (idx, cmp(oppose(t.op))?, FValue::Int((now() - dur) as u32 as i64))
        }
        Crit::RmTime => {
            let deleted = ctx.smi.map_or(false, |i| ctx.schema.reg.smi(i).sm.flags & lamplighter_config::smi::SM_DELETED != 0);
            if !deleted {
                log(ctx.log, LVL_CRIT, b"rm_time condition out of a 'remove' policy");
                return Err(());
            }
            let dur = crate::matching::time_modify(ctx.log, int(&t.val), ctx.time_mod);
            (ATTR_INDEX_RM_TIME, cmp(oppose(t.op))?, FValue::Int((now() - dur) as u32 as i64))
        }
        Crit::SmInfo => {
            use lamplighter_config::smi::{CritType, DbType as SDb, SmAttr};
            let Some(attr) = ctx.schema.reg.attr_get(ctx.log, ctx.smi, &t.attr_name) else {
                log(ctx.log, LVL_CRIT, &cat!(b"couldn't find criteria '", t.attr_name, b"' in context"));
                return Err(());
            };
            let idx = attr.index();
            log(ctx.log, LVL_FULL, format!("Attribute index of '{}' = {}|{}", String::from_utf8_lossy(&t.attr_name),
                flags_hex(idx & ATTR_INDEX_FLG_MASK), idx & !ATTR_INDEX_FLG_MASK).as_bytes());
            let def = match attr {
                SmAttr::Status { .. } => &crate::matching::STATUS_DEF,
                SmAttr::Info { def, .. } => def,
            };
            // set_filter_value_generic
            let mut opp = false;
            let v = match def.db_type {
                SDb::Text => FValue::Str(Some(s(&t.val))),
                SDb::Int | SDb::Uint if def.crit_type == CritType::Duration => {
                    if t.op == Comp::Equal && int(&t.val) == 0 {
                        FValue::Int(0)
                    } else {
                        opp = true;
                        let v = now() - int(&t.val);
                        FValue::Int(if def.db_type == SDb::Int { v as i32 as i64 } else { v as u32 as i64 })
                    }
                }
                SDb::Int | SDb::Uint | SDb::Bool | SDb::Short | SDb::Ushort => FValue::Int(int(&t.val)),
                SDb::Bigint | SDb::Biguint => FValue::Int(int(&t.val)),
                SDb::EnumFtype => {
                    let ty = int(&t.val) as usize;
                    FValue::Str(crate::attrset::TYPE_DB_NAMES.get(ty).filter(|_| ty > 0).map(|x| x.as_bytes().to_vec()))
                }
                SDb::Id => {
                    log(ctx.log, LVL_MAJOR, b"Criteria type non supported: ID");
                    return Err(());
                }
                SDb::StripeInfo | SDb::StripeItems => {
                    log(ctx.log, LVL_MAJOR, b"Criteria type non supported: STRIPE_INFO/STRIPE_ITEMS");
                    return Err(());
                }
                _ => {
                    log(ctx.log, LVL_MAJOR, b"Unexpected criteria type in set_filter_value_generic()");
                    return Err(());
                }
            };
            (idx, cmp(if opp { oppose(t.op) } else { t.op })?, v)
        }
        Crit::Fileclass => (ATTR_INDEX_FILECLASS, cmp(t.op)?, FValue::Str(Some(s(&t.val)))),
        Crit::Status => {
            let smi = ctx.smi.expect("status filter with no status manager in the context");
            (ATTR_INDEX_FLG_STATUS | smi, cmp(t.op)?, FValue::Str(Some(s(&t.val))))
        }
        Crit::Projid if cfg!(feature = "lustre") => (ATTR_INDEX_PROJID, cmp(t.op)?, FValue::Int(int(&t.val) as u32 as i32 as i64)),
        Crit::Pool if cfg!(feature = "lustre") => (ATTR_INDEX_STRIPE_INFO, cmp(t.op)?, FValue::Str(Some(s(&t.val)))),
        Crit::Ost if cfg!(feature = "lustre") => (ATTR_INDEX_STRIPE_ITEMS, cmp(t.op)?, FValue::Int(int(&t.val) as u32 as i64)),
        // xattrs (and the Lustre criteria of a POSIX build) never become SQL
        _ => return Err(()),
    })
}

/// cond2sql_ok: can (part of) this expression become SQL?
pub fn cond2sql_ok(ctx: &Ctx, e: &Node, numbers: bool) -> bool {
    match e {
        Node::Unary(_, a) => cond2sql_ok(ctx, a, numbers),
        Node::Condition(t) => match criteria2filter(ctx, t, numbers) {
            Ok((i, _, _)) if i & ATTR_INDEX_FLG_UNSPEC == 0 => {
                !(is_gen_field(i) || is_dirattr(i) || is_funcattr(i))
            }
            _ => false,
        },
        Node::Binary(_, a, b) => cond2sql_ok(ctx, a, numbers) || cond2sql_ok(ctx, b, numbers),
        Node::Constant(_) => false,
    }
}

/// is_simple_expr
fn is_simple_expr(l: &LogState, e: &Node, depth: i32, op_ctx: BoolOp) -> bool {
    match e {
        Node::Unary(op, a) => {
            if *op != BoolOp::Not {
                log(l, LVL_CRIT, format!("Invalid unary operator {} in is_simple_expr()", *op as i32).as_bytes());
                return false;
            }
            matches!(**a, Node::Condition(_))
        }
        Node::Binary(op, a, b) => {
            if depth > 2 {
                log(l, LVL_EVENT, format!("Too many levels of nested parenthesis in expression ({depth} levels). Consider simplifying it.").as_bytes());
                return false;
            }
            if *op == op_ctx {
                is_simple_expr(l, a, depth, op_ctx) && is_simple_expr(l, b, depth, op_ctx)
            } else {
                is_simple_expr(l, a, depth + 1, *op) && is_simple_expr(l, b, depth + 1, *op)
            }
        }
        _ => true,
    }
}

/// allow_null
fn allow_null(ctx: &Ctx, index: u32, comp: Cmp, val: &FValue) -> bool {
    if matches!(comp, Cmp::IsNull | Cmp::NotNull) {
        return false;
    }
    if matches!(field_type(ctx.schema, index), DbType::Text | DbType::EnumFtype) {
        let empty = match val {
            FValue::Str(None) => true,
            FValue::Str(Some(s)) => s.is_empty(),
            _ => false,
        };
        return match comp {
            Cmp::Equal | Cmp::Like | Cmp::Ilike => empty,
            Cmp::NotEqual | Cmp::Unlike | Cmp::Iunlike => !empty,
            _ => {
                log(ctx.log, LVL_CRIT, b"Warning: unhandled case in allow_null(), line 397");
                true
            }
        };
    }
    true
}

fn flags_hex(f: u32) -> String {
    if f == 0 { "0".to_string() } else { format!("0X{f:X}") }
}

/// append_simple_expr
#[allow(clippy::too_many_arguments)]
fn append_simple_expr(ctx: &Ctx, e: &Node, filter: &mut Filter, expr_flag: u32, depth: i32, op_ctx: BoolOp,
                      numbers: bool) -> Result<(), i32> {
    let l = ctx.log;
    let count_orig = filter.items.len();
    if depth > 2 {
        log(l, LVL_EVENT, format!("Too many levels of nested parenthesis in expression ({depth} levels). Consider simplifying it.").as_bytes());
        return Err(DB_INVALID_ARG);
    }
    match e {
        Node::Unary(op, a) => {
            if *op != BoolOp::Not {
                log(l, LVL_CRIT, format!("Invalid unary operator {} in append_simple_expr()", *op as i32).as_bytes());
                return Err(DB_INVALID_ARG);
            }
            append_simple_expr(ctx, a, filter, expr_flag | FILTER_FLAG_NOT_BEGIN | FILTER_FLAG_NOT_END, depth + 1,
                               op_ctx, numbers)
        }
        Node::Condition(t) => {
            if !cond2sql_ok(ctx, e, numbers) {
                return Ok(());
            }
            let (index, comp, val) = criteria2filter(ctx, t, numbers).expect("checked by cond2sql_ok");
            let mut flag = 0;
            if expr_flag & FILTER_FLAG_ALLOW_NULL != 0
                || (allow_null(ctx, index, comp, &val) && expr_flag & (FILTER_FLAG_NOT_BEGIN | FILTER_FLAG_NOT_END) == 0) {
                flag |= FILTER_FLAG_ALLOW_NULL;
            }
            if matches!(t.crit, Crit::Tree) || (matches!(t.crit, Crit::Path) && !t_is_absolute(t)) {
                flag |= FILTER_FLAG_ALLOC_STR;
            }
            flag |= expr_flag & (FILTER_FLAG_BEGIN | FILTER_FLAG_END | FILTER_FLAG_NOT_BEGIN | FILTER_FLAG_OR
                                 | FILTER_FLAG_NOT_END);
            log(l, LVL_FULL, format!("Appending filter on \"{}\", flags={}", ctx.schema.field_name(index),
                flags_hex(flag)).as_bytes());
            filter.add(l, index, comp, val, flag)
        }
        Node::Binary(op, a, b) => {
            let mut flag1 = if op_ctx == BoolOp::Or { FILTER_FLAG_OR } else { 0 };
            let mut flag2 = if *op == BoolOp::Or { FILTER_FLAG_OR } else { 0 };
            let new_depth;
            let mut begin_end = false;
            if *op == op_ctx {
                new_depth = depth;
                flag1 |= expr_flag & (FILTER_FLAG_BEGIN | FILTER_FLAG_NOT_BEGIN);
                flag2 |= expr_flag & (FILTER_FLAG_END | FILTER_FLAG_NOT_END);
            } else {
                new_depth = depth + 1;
                flag1 |= FILTER_FLAG_BEGIN | (expr_flag & FILTER_FLAG_NOT_BEGIN);
                flag2 |= FILTER_FLAG_END | (expr_flag & FILTER_FLAG_NOT_END);
                if expr_flag & (FILTER_FLAG_BEGIN_BLOCK | FILTER_FLAG_NOT_BEGIN) == 0 {
                    flag1 |= FILTER_FLAG_BEGIN_BLOCK;
                    flag1 &= !(FILTER_FLAG_BEGIN | FILTER_FLAG_NOT_BEGIN);
                    flag2 &= !(FILTER_FLAG_END | FILTER_FLAG_NOT_END);
                    begin_end = true;
                    match op_ctx {
                        BoolOp::Or => filter.add_block(FILTER_FLAG_OR | FILTER_FLAG_BEGIN_BLOCK),
                        BoolOp::And => filter.add_block(FILTER_FLAG_BEGIN_BLOCK),
                        _ => log(l, LVL_MAJOR, b"BOOLEXPR unhandled case"),
                    }
                }
            }
            let d1 = cond2sql_ok(ctx, a, numbers);
            let d2 = cond2sql_ok(ctx, b, numbers);
            let rc = if d1 && d2 {
                if let Err(rc) = append_simple_expr(ctx, a, filter, flag1, new_depth, *op, numbers) {
                    filter.items.truncate(count_orig);
                    return Err(rc);
                }
                let r = append_simple_expr(ctx, b, filter, flag2, new_depth, *op, numbers);
                if begin_end {
                    filter.add_block(FILTER_FLAG_END_BLOCK);
                }
                r
            } else if d1 {
                append_simple_expr(ctx, a, filter, flag1 | flag2, new_depth, *op, numbers)
            } else if d2 {
                append_simple_expr(ctx, b, filter, flag1 | flag2, new_depth, *op, numbers)
            } else {
                Ok(())
            };
            if rc.is_err() {
                filter.items.truncate(count_orig);
            }
            rc
        }
        Node::Constant(c) => {
            if *c {
                Ok(())
            } else {
                log(l, LVL_MAJOR, b"Building DB request which is always false?!");
                Err(DB_INVALID_ARG)
            }
        }
    }
}

fn t_is_absolute(t: &Triplet) -> bool {
    matches!(&t.val, CondValue::Str(s) if s.first() == Some(&b'/'))
}

/// convert_boolexpr_to_simple_filter (FILTER_FLAG_NOT: 'NOT (<expr>)',
/// added whole or not at all)
pub fn convert_boolexpr(ctx: &Ctx, e: &Node, filter: &mut Filter, flags: u32, op_ctx: BoolOp, numbers: bool)
    -> Result<(), i32> {
    if !is_simple_expr(ctx.log, e, 0, op_ctx) {
        return Err(DB_INVALID_ARG);
    }
    if flags & FILTER_FLAG_NOT != 0 {
        let not = Node::Unary(BoolOp::Not, Box::new(e.clone()));
        let prev = filter.items.len();
        let rc = append_simple_expr(ctx, &not, filter, flags & !FILTER_FLAG_NOT, 0, op_ctx, numbers);
        if rc.is_err() {
            filter.items.truncate(prev);
        }
        return rc;
    }
    append_simple_expr(ctx, e, filter, flags, 0, op_ctx, numbers)
}

// --- SQL -----------------------------------------------------------------------

/// printdbtype for a filter value (strings escaped)
pub fn print_value(conn: &Conn, out: &mut Vec<u8>, t: DbType, v: &FValue, numbers: bool) {
    match (t, v) {
        (DbType::Id, FValue::Id(id)) => out.extend_from_slice(format!("'{}'", crate::attrset::id2pk(id)).as_bytes()),
        (DbType::UidGid, FValue::Int(i)) if numbers => out.extend_from_slice((*i as i32).to_string().as_bytes()),
        (DbType::Text | DbType::UidGid, FValue::Str(s)) => match s {
            None => out.extend_from_slice(b"NULL"),
            Some(s) => {
                out.push(b'\'');
                out.extend_from_slice(&conn.escape(s));
                out.push(b'\'');
            }
        },
        (DbType::EnumFtype, FValue::Str(s)) => {
            out.push(b'\'');
            out.extend_from_slice(s.as_deref().unwrap_or(b"(null)"));
            out.push(b'\'');
        }
        (DbType::Int, FValue::Int(i)) => out.extend_from_slice((*i as i32).to_string().as_bytes()),
        (DbType::Uint, FValue::Int(i)) => out.extend_from_slice((*i as u32).to_string().as_bytes()),
        (DbType::Short, FValue::Int(i)) => out.extend_from_slice((*i as i16).to_string().as_bytes()),
        (DbType::Ushort, FValue::Int(i)) => out.extend_from_slice((*i as u16).to_string().as_bytes()),
        (DbType::Bigint, FValue::Int(i)) => out.extend_from_slice(i.to_string().as_bytes()),
        (DbType::Biguint, FValue::Int(i)) => out.extend_from_slice((*i as u64).to_string().as_bytes()),
        (DbType::Bool, FValue::Int(i)) => out.extend_from_slice(if *i != 0 { b"1" } else { b"0" }),
        (t, v) => panic!("unsupported filter value {v:?} for {t:?}"),
    }
}

/// The tables a filter can be on (table_enum, as far as filters go).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FTable {
    Main,
    Annex,
    Dnames,
    Acct,
    StripeInfo,
    StripeItems,
    /// SOFT_RM: fullpath is a real column there
    Softrm,
    /// T_NONE: every table, each field prefixed with its own
    None,
}

/// field2table (the tables of a POSIX build)
fn field2table(i: u32) -> FTable {
    if is_main_field(i) {
        FTable::Main
    } else if is_names_field(i) {
        FTable::Dnames
    } else if is_annex_field(i) {
        FTable::Annex
    } else {
        FTable::None
    }
}

impl FTable {
    fn name(self) -> &'static str {
        match self {
            FTable::Main => MAIN_TABLE,
            FTable::Annex => ANNEX_TABLE,
            FTable::Dnames => DNAMES_TABLE,
            FTable::Acct => ACCT_TABLE,
            FTable::StripeInfo => STRIPE_INFO_TABLE,
            FTable::StripeItems => STRIPE_ITEMS_TABLE,
            FTable::Softrm => SOFT_RM_TABLE,
            FTable::None => "",
        }
    }

    /// match_table, or any non-stripe field for T_NONE
    fn matches(self, s: &Schema, i: u32) -> bool {
        match self {
            FTable::Main => s.match_table(Table::Main, i),
            FTable::Annex => s.match_table(Table::Annex, i),
            FTable::Dnames => s.match_table(Table::Dnames, i),
            FTable::Acct => s.match_table(Table::Acct, i),
            FTable::StripeInfo | FTable::StripeItems => false,
            FTable::Softrm => s.match_table(Table::Softrm, i),
            FTable::None => !is_stripe_field(i),
        }
    }
}

pub const AOF_LEADING_SEP: u32 = 1 << 0;
pub const AOF_PREFIX: u32 = 1 << 2;
pub const AOF_SKIP_NAME: u32 = 1 << 3;

/// find_my_table_idx
fn find_my_table_idx(f: &Filter, cur: usize) -> usize {
    let fl = f.items[cur].flags;
    if fl & (FILTER_FLAG_BEGIN_BLOCK | FILTER_FLAG_END_BLOCK) == 0 {
        return cur;
    }
    let is_block = |j: usize| f.items[j].flags & (FILTER_FLAG_BEGIN_BLOCK | FILTER_FLAG_END_BLOCK) != 0;
    if fl & FILTER_FLAG_BEGIN_BLOCK != 0 {
        let mut j = cur;
        while j < f.items.len() && is_block(j) {
            j += 1;
        }
        j
    } else {
        let mut j = cur as isize;
        while j >= 0 && is_block(j as usize) {
            j -= 1;
        }
        j.max(0) as usize
    }
}

/// attr2filter_field: the column, or nothing for a field of another table
fn attr2filter_field(s: &Schema, out: &mut Vec<u8>, table: FTable, index: u32, prefix: bool) {
    let ft = field_type(s, index);
    if table.matches(s, index) {
        field_ref(s, out, table, index, prefix);
    } else if matches!(table, FTable::StripeItems | FTable::None) && ft == DbType::StripeItems {
        if prefix {
            out.extend_from_slice(format!("{STRIPE_ITEMS_TABLE}.").as_bytes());
        }
        out.extend_from_slice(b"ostidx");
    } else if matches!(table, FTable::StripeInfo | FTable::None) && ft == DbType::StripeInfo {
        // (the only filter on stripe information is on its pool)
        if prefix {
            out.extend_from_slice(format!("{STRIPE_INFO_TABLE}.").as_bytes());
        }
        out.extend_from_slice(b"pool_name");
    }
}

/// relative_path + fullpath_attr2db
fn fullpath_attr2db(s: &Schema, conn: &Conn, path: &[u8]) -> Option<Vec<u8>> {
    let root = &s.fs_path;
    let rel: &[u8] = if path == root.as_slice() {
        b""
    } else {
        let mut r = root.clone();
        if r.len() > 1 && r.last() != Some(&b'/') {
            r.push(b'/');
        }
        if !path.starts_with(&r) {
            // (the root with its final slash)
            logs::display(&conn.log, LVL_MAJOR, "RelPath", &cat!(b"ERROR: file path '", path,
                b"' is not under filesystem root '", r, b"'"));
            logs::display(&conn.log, LVL_MAJOR, LISTMGR_TAG, &cat!(b"fullpath ", path, b" is not under FS root ", root));
            return None;
        }
        &path[r.len()..]
    };
    Some(cat!(crate::attrset::id2pk(&s.root_id), b"/", rel))
}

/// The end of a condition: "x IS NULL" alternatives and parentheses
fn suffix(s: &Schema, out: &mut Vec<u8>, table: FTable, index: u32, prefix: bool, flags: u32) {
    if flags & FILTER_FLAG_NOT != 0 {
        if flags & FILTER_FLAG_ALLOW_NULL != 0 {
            out.extend_from_slice(b") OR ");
            attr2filter_field(s, out, table, index, prefix);
            out.extend_from_slice(b" IS NULL)");
        } else {
            out.push(b')');
        }
    } else if flags & FILTER_FLAG_ALLOW_NULL != 0 {
        out.extend_from_slice(b" OR ");
        attr2filter_field(s, out, table, index, prefix);
        out.extend_from_slice(b" IS NULL)");
    }
    if flags & FILTER_FLAG_END != 0 {
        out.push(b')');
    }
    if flags & FILTER_FLAG_NOT_END != 0 {
        out.push(b')');
    }
}

/// attr2filter_field (standard fields)
fn field_ref(s: &Schema, out: &mut Vec<u8>, table: FTable, index: u32, prefix: bool) {
    if is_funcattr(index) && table != FTable::Softrm {
        // print_func_call: fullpath is this_path(parent_id, name)
        let p = if prefix {
            let t = if table == FTable::None { field2table(index) } else { table };
            format!("{}.", t.name())
        } else {
            String::new()
        };
        out.extend_from_slice(format!("{THIS_PATH_FUNC}({p}parent_id,{p}name)").as_bytes());
        return;
    }
    if prefix {
        let t = if table == FTable::None { field2table(index) } else { table };
        out.extend_from_slice(t.name().as_bytes());
        out.push(b'.');
    }
    out.extend_from_slice(s.field_name(index).as_bytes());
}

/// filter2str: the conditions of a filter on one table; the number of
/// fields written.
pub fn filter2str(s: &Schema, conn: &Conn, out: &mut Vec<u8>, f: &mut Filter, table: FTable, flags: u32, numbers: bool)
    -> i32 {
    let leading_and = flags & AOF_LEADING_SEP != 0;
    let prefix = flags & AOF_PREFIX != 0;
    let mut nbfields = 0;
    let l = &conn.log.clone();
    for i in 0..f.items.len() {
        let index = f.items.get(find_my_table_idx(f, i)).map_or(0, |x| x.index);
        // C's "match": the table holds the field (stripe fields included);
        // T_NONE writes every field, each with its table
        let ft = if index < ATTR_COUNT || index & ATTR_INDEX_FLG_MASK != 0 { field_type(s, index) } else { DbType::Text };
        let std_m = table.matches(s, index);
        let c_match = (std_m && table != FTable::None)
            || (table == FTable::StripeItems && ft == DbType::StripeItems)
            || (table == FTable::StripeInfo && ft == DbType::StripeInfo);
        let m = c_match || table == FTable::None;
        if is_dirattr(index) {
            log(l, LVL_FULL, format!("Special filter on dir attribute '{}'", s.field_name(index)).as_bytes());
            continue;
        } else if is_gen_field(index) {
            log(l, lamplighter_config::logs::LVL_DEBUG,
                format!("Ignoring filter on generated field '{}'", s.field_name(index)).as_bytes());
            continue;
        }
        let it = f.items[i].clone();
        if m {
            match it.flags {
                FILTER_FLAG_BEGIN_BLOCK => {
                    out.extend_from_slice(if nbfields > 0 || leading_and { b" AND (" } else { b"(" });
                    nbfields = 0;
                    continue;
                }
                FILTER_FLAG_END_BLOCK => {
                    out.push(b')');
                    continue;
                }
                x if x == FILTER_FLAG_OR | FILTER_FLAG_BEGIN_BLOCK => {
                    out.extend_from_slice(if nbfields > 0 { b" OR (" } else { b"(" });
                    nbfields = 0;
                    continue;
                }
                _ => {}
            }
            if leading_and || nbfields > 0 {
                out.extend_from_slice(if it.flags & FILTER_FLAG_OR != 0 { b" OR " } else { b" AND " });
            }
            if it.flags & FILTER_FLAG_NOT_BEGIN != 0 {
                out.extend_from_slice(b"NOT (");
            }
            if it.flags & FILTER_FLAG_BEGIN != 0 {
                out.push(b'(');
            }
            if it.flags & FILTER_FLAG_NOT != 0 {
                out.extend_from_slice(if it.flags & FILTER_FLAG_ALLOW_NULL != 0 { b" (NOT (" } else { b" NOT (" });
            } else if it.flags & FILTER_FLAG_ALLOW_NULL != 0 {
                out.push(b'(');
            }
        }
        if it.flags & (FILTER_FLAG_BEGIN_BLOCK | FILTER_FLAG_END_BLOCK) != 0 {
            continue;
        }
        let insensitive = matches!(it.comp, Cmp::Ilike | Cmp::Iunlike) && index < ATTR_COUNT
            && FIELD_INFOS[index as usize].db_type == DbType::Text;
        if m && insensitive {
            out.extend_from_slice(b"CONVERT(");
        }
        attr2filter_field(s, out, table, index, prefix);
        if m && insensitive {
            out.extend_from_slice(b" USING latin1)");
        }
        if !std_m && matches!(table, FTable::StripeItems | FTable::None) && ft == DbType::StripeItems {
            // OST indexes: one, or a list
            match &it.value {
                FValue::List(l) if matches!(it.comp, Cmp::In | Cmp::NotIn) => {
                    out.extend_from_slice(compar2str(it.comp).as_bytes());
                    out.push(b'(');
                    out.extend_from_slice(l.iter().map(|v| v.to_string()).collect::<Vec<_>>().join(",").as_bytes());
                    out.push(b')');
                }
                FValue::Int(v) => out.extend_from_slice(format!("{}{}", compar2str(it.comp), *v as u32).as_bytes()),
                v => panic!("unsupported OST filter value {v:?}"),
            }
            nbfields += 1;
        } else if !std_m && matches!(table, FTable::StripeInfo | FTable::None) && ft == DbType::StripeInfo {
            // the pool name, unescaped (as C)
            let v = match &it.value {
                FValue::Str(Some(v)) => v.clone(),
                _ => b"(null)".to_vec(),
            };
            out.extend_from_slice(&cat!(compar2str(it.comp), b"'", v, b"'"));
            nbfields += 1;
        }
        if m && !std_m {
            suffix(s, out, table, index, prefix, it.flags);
        }
        if std_m {
            let mut comp = it.comp;
            if index < ATTR_COUNT && FIELD_INFOS[index as usize].flags & SEPD_LIST != 0 {
                // always match '%+<item>+%': LIKE and UNLIKE
                comp = match comp {
                    Cmp::Equal => Cmp::Like,
                    Cmp::NotEqual => Cmp::Unlike,
                    c => c,
                };
                f.items[i].comp = comp;
            }
            out.extend_from_slice(compar2str(comp).as_bytes());
            if !matches!(comp, Cmp::IsNull | Cmp::NotNull) {
                match &it.value {
                    // separated_list2match: an item is matched with '%+<item>+%'
                    FValue::Str(Some(v)) if index < ATTR_COUNT && FIELD_INFOS[index as usize].flags & SEPD_LIST != 0 => {
                        // (snprintf in a 1024-byte buffer)
                        let mut m = cat!(b"%+", v, b"+%");
                        m.truncate(1023);
                        print_value(conn, out, field_type(s, index), &FValue::Str(Some(m)), numbers);
                    }
                    // fullpath_attr2db: "<root pk>/<relative path>", or FALSE
                    // when the path is not under the filesystem root
                    FValue::Str(Some(v)) if index == ATTR_INDEX_FULLPATH && table != FTable::Softrm => match fullpath_attr2db(s, conn, v) {
                        Some(rel) => print_value(conn, out, DbType::Text, &FValue::Str(Some(rel)), numbers),
                        None => out.extend_from_slice(b"FALSE"),
                    },
                    v => print_value(conn, out, field_type(s, index), v, numbers),
                }
            }
            nbfields += 1;
            if it.flags & FILTER_FLAG_NOT != 0 {
                if it.flags & FILTER_FLAG_ALLOW_NULL != 0 {
                    out.extend_from_slice(b") OR ");
                    field_ref(s, out, table, index, prefix);
                    out.extend_from_slice(b" IS NULL)");
                } else {
                    out.push(b')');
                }
            } else if it.flags & FILTER_FLAG_ALLOW_NULL != 0 {
                out.extend_from_slice(b" OR ");
                field_ref(s, out, table, index, prefix);
                out.extend_from_slice(b" IS NULL)");
            }
            if it.flags & FILTER_FLAG_END != 0 {
                out.push(b')');
            }
            if it.flags & FILTER_FLAG_NOT_END != 0 {
                out.push(b')');
            }
        }
    }
    nbfields
}

/// struct field_count
#[derive(Clone, Copy, Debug, Default)]
pub struct FieldCount {
    pub nb_main: i32,
    pub nb_annex: i32,
    pub nb_names: i32,
    pub nb_stripe_info: i32,
    pub nb_stripe_items: i32,
}

/// filter_where
pub fn filter_where(s: &Schema, conn: &Conn, f: &mut Filter, counts: &mut FieldCount, out: &mut Vec<u8>, flags: u32,
                    numbers: bool) -> i32 {
    let mut all = 0;
    let n = filter2str(s, conn, out, f, FTable::Main, (flags & AOF_LEADING_SEP) | AOF_PREFIX, numbers);
    if n > 0 {
        counts.nb_main += n;
        all += n;
    }
    let lead = if all > 0 { AOF_LEADING_SEP } else { 0 };
    let n = filter2str(s, conn, out, f, FTable::Annex, lead | (flags & AOF_LEADING_SEP) | AOF_PREFIX, numbers);
    if n > 0 {
        counts.nb_annex += n;
        all += n;
    }
    if flags & AOF_SKIP_NAME == 0 {
        let lead = if all > 0 { AOF_LEADING_SEP } else { 0 };
        let n = filter2str(s, conn, out, f, FTable::Dnames, lead | (flags & AOF_LEADING_SEP) | AOF_PREFIX, numbers);
        if n > 0 {
            counts.nb_names += n;
            all += n;
        }
    }
    // stripes are only managed for Lustre filesystems
    if cfg!(feature = "lustre") {
        for (t, c) in [(FTable::StripeInfo, &mut counts.nb_stripe_info), (FTable::StripeItems, &mut counts.nb_stripe_items)] {
            let lead = if all > 0 { AOF_LEADING_SEP } else { 0 };
            let n = filter2str(s, conn, out, f, t, lead | (flags & AOF_LEADING_SEP) | AOF_PREFIX, numbers);
            if n > 0 {
                *c += n;
                all += n;
            }
        }
    }
    all
}

/// filter_from: the table junction; returns the first table.
pub fn filter_from(counts: &FieldCount, from: &mut Vec<u8>, first: Option<&'static str>, flags: u32)
    -> (Option<&'static str>, bool) {
    let mut first = if flags & AOF_LEADING_SEP == 0 { None } else { first };
    let mut distinct = false;
    let mut add = |t: &'static str, first: &mut Option<&'static str>| match first {
        None => {
            *first = Some(t);
            from.extend_from_slice(t.as_bytes());
        }
        Some(f) => from.extend_from_slice(format!(" LEFT JOIN {t} ON {f}.id={t}.id").as_bytes()),
    };
    if counts.nb_main > 0 {
        add(MAIN_TABLE, &mut first);
    }
    if counts.nb_annex > 0 {
        add(ANNEX_TABLE, &mut first);
    }
    if counts.nb_names > 0 && flags & AOF_SKIP_NAME == 0 {
        distinct = true;
        add(DNAMES_TABLE, &mut first);
    }
    if counts.nb_stripe_info > 0 {
        add(STRIPE_INFO_TABLE, &mut first);
    }
    if counts.nb_stripe_items > 0 {
        distinct = true;
        add(STRIPE_ITEMS_TABLE, &mut first);
    }
    (first, distinct)
}
