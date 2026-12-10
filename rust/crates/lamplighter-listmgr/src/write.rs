// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/list_mgr/listmgr_insert.c,
// listmgr_update.c, listmgr_remove.c (single entries) and
// listmgr_common.c (print_attr_value, attrset2valuelist,
// attrset2updatelist, transactions) (Copyright (C) CEA/DAM, CeCILL-C).

//! The list manager's writes (stage 5a): inserting, updating and
//! removing entries, in transactions as the configuration's
//! commit_behavior says, with the C code's SQL and messages.

use lamplighter_config::attrs::*;
use lamplighter_config::cat;
use lamplighter_config::logs::{self, LVL_CRIT, LVL_DEBUG, LVL_MAJOR};
use lamplighter_config::smi::DbType;

use crate::attrset::{id2pk, AttrSet};
use crate::filter::{field_type, print_value, FValue};
use crate::fsinfo::EntryId;
use crate::lmgr::Lmgr;
use crate::rc::*;
use crate::schema::*;
use crate::LISTMGR_TAG;

/// AOF_GENERIC_VAL: "field=VALUES(field)"
const GENERIC_VAL: u32 = 1 << 1;

/// HNAME_DEF: the hash of a name in its directory
const HNAME_DEF: &str = "sha1(CONCAT(parent_id,'/',name))";

/// DMASK
pub fn dmask(m: &AttrMask) -> String {
    let h32 = |v: u32| if v == 0 { "0".to_string() } else { format!("0X{v:X}") };
    let h64 = |v: u64| if v == 0 { "0".to_string() } else { format!("0X{v:X}") };
    format!("{}/{}/{}", h32(m.std), h32(m.status), h64(m.sm_info))
}

/// An attribute's value, typed as its column (print_attr_value)
fn attr_value(s: &Schema, a: &AttrSet, i: u32, numbers: bool) -> (DbType, FValue) {
    if is_status_field(i) {
        let v = a.status.get((i & !ATTR_INDEX_FLG_STATUS) as usize).cloned().flatten();
        return (DbType::Text, FValue::Str(v));
    }
    if is_sm_info_field(i) {
        let k = (i & !ATTR_INDEX_FLG_SMINFO) as usize;
        let t = s.reg.attrs[k].def.db_type;
        let raw = a.sm_info.get(k).cloned().flatten();
        return match t {
            DbType::Text => (t, FValue::Str(raw)),
            _ => {
                let raw = raw.unwrap_or_default();
                let v = String::from_utf8_lossy(lamplighter_config::cstr(&raw)).trim().to_string();
                (t, FValue::Int(v.parse::<i64>().or_else(|_| v.parse::<u64>().map(|u| u as i64)).unwrap_or(0)))
            }
        };
    }
    let t = field_type(s, i);
    let u = |v: u64| FValue::Int(v as i64);
    let v = match i {
        ATTR_INDEX_PARENT_ID => FValue::Id(a.parent_id),
        ATTR_INDEX_NAME => FValue::Str(Some(a.name.clone())),
        ATTR_INDEX_PATH_UPDATE => u(a.path_update as u64),
        ATTR_INDEX_FULLPATH => FValue::Str(Some(a.fullpath.clone())),
        ATTR_INDEX_UID | ATTR_INDEX_GID => {
            let o = if i == ATTR_INDEX_UID { &a.uid } else { &a.gid };
            if numbers { FValue::Int(o.num as i64) } else { FValue::Str(Some(o.txt.clone())) }
        }
        ATTR_INDEX_PROJID => u(a.projid as u64),
        ATTR_INDEX_SIZE => u(a.size),
        ATTR_INDEX_BLOCKS => u(a.blocks),
        ATTR_INDEX_CREATION_TIME => u(a.creation_time),
        ATTR_INDEX_LAST_ACCESS => u(a.last_access),
        ATTR_INDEX_LAST_MOD => u(a.last_mod),
        ATTR_INDEX_LAST_MDCHANGE => u(a.last_mdchange),
        ATTR_INDEX_TYPE => FValue::Str(Some(a.type_.clone())),
        ATTR_INDEX_MODE => u(a.mode as u64),
        ATTR_INDEX_NLINK => u(a.nlink),
        ATTR_INDEX_MD_UPDATE => u(a.md_update as u64),
        ATTR_INDEX_INVALID => u(a.invalid as u64),
        ATTR_INDEX_FILECLASS => {
            // separated_list2db: "+<list>+", in 1024 bytes
            let mut v = cat!(b"+", a.fileclass, b"+");
            v.truncate(1023);
            FValue::Str(Some(v))
        }
        ATTR_INDEX_CLASS_UPDATE => u(a.class_update as u64),
        ATTR_INDEX_LINK => FValue::Str(Some(a.link.clone())),
        ATTR_INDEX_RM_TIME => u(a.rm_time as u64),
        _ => panic!("no value for attribute {i}"),
    };
    (t, v)
}

/// The attributes of `m` in table `t`, in attr_index_iter order
fn table_attrs(s: &Schema, m: &AttrMask, t: Table) -> Vec<u32> {
    let mut out = Vec::new();
    let mut cookie = -1;
    while let Some(i) = s.attr_index_iter(0, &mut cookie) {
        if mask_test(m, i) && s.match_table(t, i) {
            out.push(i);
        }
    }
    out
}

/// attrset2valuelist
fn valuelist(lmgr: &Lmgr, s: &Schema, out: &mut Vec<u8>, a: &AttrSet, t: Table, leading: bool, numbers: bool) -> usize {
    let attrs = table_attrs(s, &a.mask, t);
    for (n, &i) in attrs.iter().enumerate() {
        if leading || n > 0 {
            out.push(b',');
        }
        let (ty, v) = attr_value(s, a, i, numbers);
        print_value(&lmgr.conn, out, ty, &v, numbers);
    }
    attrs.len()
}

/// check_read_only_fields
fn read_only(m: &AttrMask) -> u32 {
    (0..ATTR_COUNT).filter(|&i| is_read_only_field(i) && m.std & mask(i) != 0).fold(0, |acc, i| acc | mask(i))
}

/// attrset2updatelist: Err(DB_READ_ONLY_ATTR) with read-only fields
fn updatelist(lmgr: &Lmgr, s: &Schema, out: &mut Vec<u8>, a: &AttrSet, t: Table, flags: u32, leading: bool,
              numbers: bool) -> Result<usize, i32> {
    if read_only(&a.mask) != 0 {
        logs::display(&lmgr.conn.log, LVL_CRIT, LISTMGR_TAG, format!("Error: trying to update read only values: attr_mask={}",
            dmask(&AttrMask { std: read_only(&a.mask), status: 0, sm_info: 0 })).as_bytes());
        return Err(DB_READ_ONLY_ATTR);
    }
    let attrs = table_attrs(s, &a.mask, t);
    for (n, &i) in attrs.iter().enumerate() {
        if leading || n > 0 {
            out.push(b',');
        }
        let f = s.field_name(i);
        out.extend_from_slice(format!("{f}=").as_bytes());
        if flags & GENERIC_VAL != 0 {
            out.extend_from_slice(format!("VALUES({f})").as_bytes());
        } else {
            let (ty, v) = attr_value(s, a, i, numbers);
            print_value(&lmgr.conn, out, ty, &v, numbers);
        }
    }
    Ok(attrs.len())
}

/// attrmask2fieldlist (no function attributes: they are read-only)
fn fieldlist(s: &Schema, out: &mut Vec<u8>, m: &AttrMask, t: Table, leading: bool) -> usize {
    let attrs = table_attrs(s, m, t);
    for (n, &i) in attrs.iter().enumerate() {
        if leading || n > 0 {
            out.push(b',');
        }
        out.extend_from_slice(s.field_name(i).as_bytes());
    }
    attrs.len()
}

impl Lmgr {
    /// lmgr_begin
    pub fn begin(&mut self) -> Result<(), i32> {
        match self.commit_behavior {
            0 => Ok(()),
            1 => self.conn.exec(b"BEGIN", false, false).map(|_| ()),
            _ => {
                if self.last_commit == 0 {
                    self.conn.exec(b"BEGIN", false, false)?;
                }
                self.last_commit += 1;
                Ok(())
            }
        }
    }

    /// lmgr_rollback
    pub fn rollback(&mut self) {
        if self.commit_behavior == 0 {
            return;
        }
        let _ = self.conn.exec(b"ROLLBACK", false, false);
        self.last_commit = 0;
    }

    /// lmgr_commit
    pub fn commit(&mut self) -> Result<(), i32> {
        match self.commit_behavior {
            0 => Ok(()),
            1 => self.conn.exec(b"COMMIT", false, false).map(|_| ()),
            b => {
                if self.last_commit % b == 0 || self.force_commit {
                    self.conn.exec(b"COMMIT", false, false)?;
                    self.last_commit = 0;
                }
                Ok(())
            }
        }
    }

    /// ListMgr_FlushCommit (lmgr_flush_commit)
    pub fn flush_commit(&mut self) -> Result<(), i32> {
        if self.commit_behavior > 1 && self.last_commit != 0 {
            self.conn.exec(b"COMMIT", false, false)?;
            self.last_commit = 0;
        }
        Ok(())
    }

    /// The step of a transaction: Ok, or Err with "retry" (true) or not
    pub(crate) fn step(&mut self, r: Result<(), i32>, func: &'static str, line: u32) -> Result<(), (i32, bool)> {
        match r {
            Ok(()) => Ok(()),
            Err(rc) => {
                self.cancelled = false;
                let retry = self.delayed_retry(rc, func, line);
                // retry_status 2: the daemon is shutting down
                Err((if self.cancelled { crate::rc::DB_RBH_SIG_SHUTDOWN } else { rc }, retry))
            }
        }
    }
}

/// no_name_warning
fn no_name_warning(lmgr: &Lmgr, pk: &str, a: &AttrSet, count: usize) {
    let msg = if count > 1 { format!("{count} entries") } else { "entry".to_string() };
    let name: &[u8] = if a.has(ATTR_INDEX_NAME) { &a.name } else { b"" };
    let parent = if a.has(ATTR_INDEX_PARENT_ID) { id2pk(&a.parent_id) } else { String::new() };
    logs::display(&lmgr.conn.log, LVL_MAJOR, LISTMGR_TAG, &cat!(format!("WARNING: {msg} created without name or parent information: pk='{pk}', name='"),
        name, format!("', parent='{parent}'")));
}

/// entry_filter: whether an entry goes into a table
fn entry_filter(lmgr: &Lmgr, s: &Schema, t: Table, update: bool, pk: &str, a: &AttrSet) -> bool {
    match t {
        Table::Main => !table_attrs(s, &a.mask, Table::Main).is_empty(),
        Table::Dnames => {
            if !a.has(ATTR_INDEX_NAME) || !a.has(ATTR_INDEX_PARENT_ID) {
                if !update {
                    no_name_warning(lmgr, pk, a, 1);
                }
                return false;
            }
            true
        }
        Table::Annex => !table_attrs(s, &a.mask, Table::Annex).is_empty(),
        _ => true,
    }
}

/// run_batch_insert
#[allow(clippy::too_many_arguments)]
fn run_batch_insert(lmgr: &mut Lmgr, s: &Schema, full: &AttrMask, pks: &[String], attrs: &[AttrSet], t: Table,
                    update: bool, id_is_pk: bool, extra: Option<(&str, &str)>, numbers: bool) -> Result<(), i32> {
    let mut req = format!("INSERT INTO {}(id", t.name()).into_bytes();
    if fieldlist(s, &mut req, full, t, true) == 0 && extra.is_none() {
        return Ok(());
    }
    match extra {
        Some((name, _)) => req.extend_from_slice(format!(",{name}) VALUES ").as_bytes()),
        None => req.extend_from_slice(b") VALUES "),
    }
    let mut first = true;
    for (pk, a) in pks.iter().zip(attrs) {
        if !entry_filter(lmgr, s, t, update, pk, a) {
            continue;
        }
        req.extend_from_slice(format!("{}('{pk}'", if first { "" } else { "," }).as_bytes());
        valuelist(lmgr, s, &mut req, a, t, true, numbers);
        match extra {
            Some((_, v)) => req.extend_from_slice(format!(",{v})").as_bytes()),
            None => req.push(b')'),
        }
        first = false;
    }
    if update {
        req.extend_from_slice(b" ON DUPLICATE KEY UPDATE ");
        if !id_is_pk {
            req.extend_from_slice(b"id=VALUES(id),");
        }
        let fake = AttrSet { mask: *full, ..attrs[0].clone() };
        updatelist(lmgr, s, &mut req, &fake, t, GENERIC_VAL, false, numbers)?;
    }
    lmgr.conn.exec(&req, false, false).map(|_| ())
}

/// table_mask_compat: one mask must contain the other for each table
pub fn batch_compat(s: &Schema, m1: &AttrMask, m2: &AttrMask) -> bool {
    for t in [Table::Main, Table::Dnames, Table::Annex] {
        let a = table_attrs(s, m1, t);
        let b = table_attrs(s, m2, t);
        // table_mask_compat: equal, or one empty
        if !(a == b || a.is_empty() || b.is_empty()) {
            return false;
        }
    }
    // and the stripe attributes (stripe_attr_set)
    #[cfg(feature = "lustre")]
    {
        let stripes = |m: &AttrMask| (mask_test(m, ATTR_INDEX_STRIPE_INFO), mask_test(m, ATTR_INDEX_STRIPE_ITEMS));
        let (a, b) = (stripes(m1), stripes(m2));
        if !(a == b || a == (false, false) || b == (false, false)) {
            return false;
        }
    }
    true
}

/// listmgr_batch_insert_no_tx
pub fn batch_insert_no_tx(lmgr: &mut Lmgr, s: &Schema, ids: &[EntryId], attrs: &[AttrSet], update: bool, numbers: bool)
    -> Result<(), i32> {
    let mut full = AttrMask::NULL;
    for a in attrs {
        full = full.or(&a.mask);
    }
    for a in attrs {
        if !batch_compat(s, &full, &a.mask) {
            logs::display(&lmgr.conn.log, LVL_MAJOR, LISTMGR_TAG, format!("Incompatible attr mask in batched operation: {} vs. {}",
                dmask(&a.mask), dmask(&full)).as_bytes());
            return Err(DB_INVALID_ARG);
        }
    }
    let pks: Vec<String> = ids.iter().map(id2pk).collect();
    run_batch_insert(lmgr, s, &full, &pks, attrs, Table::Main, update, true, None, numbers)?;
    if mask_test(&full, ATTR_INDEX_NAME) && mask_test(&full, ATTR_INDEX_PARENT_ID) {
        run_batch_insert(lmgr, s, &full, &pks, attrs, Table::Dnames, true, false, Some(("pkn", HNAME_DEF)), numbers)?;
    } else if !update {
        no_name_warning(lmgr, &pks[0], &attrs[0], attrs.len());
    }
    run_batch_insert(lmgr, s, &full, &pks, attrs, Table::Annex, true, true, None, numbers)?;
    #[cfg(feature = "lustre")]
    if mask_test(&full, ATTR_INDEX_STRIPE_INFO) || mask_test(&full, ATTR_INDEX_STRIPE_ITEMS) {
        let validators: Vec<i32> = attrs.iter().map(stripe_validator).collect();
        let refs: Vec<&AttrSet> = attrs.iter().collect();
        batch_insert_stripe_info(lmgr, &pks, &validators, &refs, true)?;
    }
    Ok(())
}

/// The retry loop of a one-transaction operation, with C's line numbers
fn in_transaction(lmgr: &mut Lmgr, func: &'static str, lines: (u32, u32, u32, u32), log_failure: bool,
                  mut op: impl FnMut(&mut Lmgr) -> Result<(), i32>) -> Result<(), i32> {
    loop {
        let r = lmgr.begin();
        match lmgr.step(r, func, lines.0) {
            Ok(()) => {}
            Err((_, true)) => continue,
            Err((rc, false)) => return Err(rc),
        }
        let r = op(lmgr);
        match lmgr.step(r, func, lines.1) {
            Ok(()) => {}
            Err((_, true)) => continue,
            Err((rc, false)) => {
                lmgr.rollback();
                if log_failure {
                    let e = lmgr.conn.error();
                    logs::display(&lmgr.conn.log, LVL_CRIT, LISTMGR_TAG,
                        &cat!(format!("DB query failed in {func} line {}: code={rc}: ", lines.2), e));
                }
                return Err(rc);
            }
        }
        let r = lmgr.commit();
        match lmgr.step(r, func, lines.3) {
            Err((_, true)) => continue,
            Err((rc, false)) => return Err(rc),
            Ok(()) => return Ok(()),
        }
    }
}

/// ListMgr_Insert
pub fn insert(lmgr: &mut Lmgr, s: &Schema, id: &EntryId, a: &AttrSet, update: bool, numbers: bool) -> Result<(), i32> {
    let r = in_transaction(lmgr, "ListMgr_Insert", (270, 279, 289, 294), true,
        |l| batch_insert_no_tx(l, s, std::slice::from_ref(id), std::slice::from_ref(a), update, numbers));
    if r.is_ok() {
        lmgr.nbop[crate::lmgr::OPIDX_INSERT] += 1;
    }
    r
}

/// ListMgr_BatchInsert
pub fn batch_insert(lmgr: &mut Lmgr, s: &Schema, ids: &[EntryId], attrs: &[AttrSet], update: bool, numbers: bool)
    -> Result<(), i32> {
    if ids.is_empty() {
        return Ok(());
    }
    let ro = read_only(&attrs[0].mask);
    if ro != 0 {
        logs::display(&lmgr.conn.log, LVL_MAJOR, LISTMGR_TAG, format!("Error: trying to insert read only values: attr_mask={}",
            dmask(&AttrMask { std: ro, status: 0, sm_info: 0 })).as_bytes());
        return Err(DB_INVALID_ARG);
    }
    let r = in_transaction(lmgr, "ListMgr_BatchInsert", (336, 346, 356, 362), true,
        |l| batch_insert_no_tx(l, s, ids, attrs, update, numbers));
    if r.is_ok() {
        let k = if update { crate::lmgr::OPIDX_UPDATE } else { crate::lmgr::OPIDX_INSERT };
        lmgr.nbop[k] += ids.len() as u32;
    }
    r
}

/// ListMgr_Update
pub fn update(lmgr: &mut Lmgr, s: &Schema, id: &EntryId, a: &AttrSet, numbers: bool) -> Result<(), i32> {
    let ro = read_only(&a.mask);
    if ro != 0 {
        logs::display(&lmgr.conn.log, LVL_MAJOR, LISTMGR_TAG, format!("Error: trying to update read only values: attr_mask={}",
            dmask(&AttrMask { std: ro, status: 0, sm_info: 0 })).as_bytes());
        return Err(DB_INVALID_ARG);
    }
    let pk = id2pk(id);
    'retry: loop {
        let r = lmgr.begin();
        if let Err((_, true)) = lmgr.step(r, "ListMgr_Update", 53) {
            continue;
        }
        let run = |lmgr: &mut Lmgr, req: Vec<u8>, line: u32| -> Result<(), (i32, bool)> {
            let r = lmgr.conn.exec(&req, false, false).map(|_| ());
            lmgr.step(r, "ListMgr_Update", line)
        };
        let fail = |lmgr: &mut Lmgr, e: (i32, bool)| -> Option<i32> {
            if e.1 {
                return None;
            }
            lmgr.rollback();
            Some(e.0)
        };
        if !table_attrs(s, &a.mask, Table::Main).is_empty() {
            let mut req = format!("UPDATE {MAIN_TABLE} SET ").into_bytes();
            if updatelist(lmgr, s, &mut req, a, Table::Main, 0, false, numbers)? > 0 {
                req.extend_from_slice(format!(" WHERE id='{pk}'").as_bytes());
                if let Err(e) = run(lmgr, req, 67) {
                    match fail(lmgr, e) {
                        None => continue 'retry,
                        Some(rc) => return Err(rc),
                    }
                }
            }
        }
        if a.has(ATTR_INDEX_NAME) && a.has(ATTR_INDEX_PARENT_ID) {
            let mut req = format!("INSERT INTO {DNAMES_TABLE}(id").into_bytes();
            fieldlist(s, &mut req, &a.mask, Table::Dnames, true);
            req.extend_from_slice(format!(",pkn) VALUES ('{pk}'").as_bytes());
            valuelist(lmgr, s, &mut req, a, Table::Dnames, true, numbers);
            req.extend_from_slice(format!(",{HNAME_DEF}) ON DUPLICATE KEY UPDATE id=VALUES(id)").as_bytes());
            updatelist(lmgr, s, &mut req, a, Table::Dnames, GENERIC_VAL, true, numbers)?;
            if let Err(e) = run(lmgr, req, 89) {
                match fail(lmgr, e) {
                    None => continue 'retry,
                    Some(rc) => return Err(rc),
                }
            }
        } else if a.has(ATTR_INDEX_NAME) || a.has(ATTR_INDEX_PARENT_ID) {
            let set = |b: bool| if b { "is set" } else { "is not set" };
            logs::display(&lmgr.conn.log, LVL_DEBUG, LISTMGR_TAG, format!(
                "WARNING: missing attribute to update name information (entry '{pk}'): name {}, parent_id {}",
                set(a.has(ATTR_INDEX_NAME)), set(a.has(ATTR_INDEX_PARENT_ID))).as_bytes());
        }
        if !table_attrs(s, &a.mask, Table::Annex).is_empty() {
            let mut req = format!("UPDATE {ANNEX_TABLE} SET ").into_bytes();
            if updatelist(lmgr, s, &mut req, a, Table::Annex, 0, false, numbers)? > 0 {
                req.extend_from_slice(format!(" WHERE id='{pk}'").as_bytes());
                if let Err(e) = run(lmgr, req, 113) {
                    match fail(lmgr, e) {
                        None => continue 'retry,
                        Some(rc) => return Err(rc),
                    }
                }
            }
        }
        #[cfg(feature = "lustre")]
        if a.has(ATTR_INDEX_STRIPE_INFO) {
            let mut only = AttrSet::default();
            only.mask.set_index(ATTR_INDEX_STRIPE_INFO);
            only.stripe_info = a.stripe_info.clone();
            if a.has(ATTR_INDEX_STRIPE_ITEMS) {
                only.mask.set_index(ATTR_INDEX_STRIPE_ITEMS);
                only.stripe_items = a.stripe_items.clone();
            }
            let r = batch_insert_stripe_info(lmgr, &[pk.clone()], &[a.stripe_info.validator], &[&only], true);
            if let Err(e) = lmgr.step(r, "ListMgr_Update", 135) {
                match fail(lmgr, e) {
                    None => continue 'retry,
                    Some(rc) => return Err(rc),
                }
            }
        }
        let r = lmgr.commit();
        match lmgr.step(r, "ListMgr_Update", 143) {
            Err((_, true)) => continue,
            Err((rc, false)) => return Err(rc),
            Ok(()) => {
                lmgr.nbop[crate::lmgr::OPIDX_UPDATE] += 1;
                return Ok(());
            }
        }
    }
}

/// listmgr_remove_single: one DELETE over the tables but `exclude`
pub(crate) fn remove_single(lmgr: &mut Lmgr, pk: &str, exclude: &str) -> Result<(), i32> {
    let (mut fields, mut tables, mut where_) = (String::new(), String::new(), String::new());
    let mut first: Option<&str> = None;
    let mut tabs: Vec<(&str, &str)> = vec![(MAIN_TABLE, "M"), (ANNEX_TABLE, "A"), (DNAMES_TABLE, "N")];
    if cfg!(feature = "lustre") {
        tabs.push((STRIPE_INFO_TABLE, "I"));
        tabs.push((STRIPE_ITEMS_TABLE, "S"));
    }
    for (name, alias) in tabs {
        if name == exclude {
            continue;
        }
        fields.push_str(&format!("{}{alias}.*", if first.is_none() { "" } else { "," }));
        if tables.is_empty() {
            first = Some(alias);
            tables = format!("{name} {alias}");
        } else {
            tables.push_str(&format!(" LEFT JOIN {name} {alias} ON {}.id = {alias}.id", first.unwrap_or("")));
        }
        if where_.is_empty() {
            where_ = format!("{alias}.id='{pk}'");
        }
    }
    let req = format!("DELETE {fields} FROM {tables} WHERE {where_}");
    lmgr.conn.exec(req.as_bytes(), false, false).map(|_| ())
}

/// listmgr_remove_no_tx
pub fn remove_no_tx(lmgr: &mut Lmgr, id: &EntryId, a: Option<&AttrSet>, last: bool) -> Result<(), i32> {
    let pk = id2pk(id);
    if last {
        remove_single(lmgr, &pk, DNAMES_TABLE)?;
    } else {
        let q = format!("UPDATE {MAIN_TABLE} SET nlink=nlink-1 WHERE id='{pk}' AND nlink>0");
        lmgr.conn.exec(q.as_bytes(), false, false)?;
    }
    match a {
        Some(a) if a.has(ATTR_INDEX_PARENT_ID) && a.has(ATTR_INDEX_NAME) => {
            let ppk = id2pk(&a.parent_id);
            let esc = lmgr.conn.escape(lamplighter_config::cstr(&a.name));
            let q = cat!(format!("DELETE FROM {DNAMES_TABLE} WHERE pkn=sha1(CONCAT('{ppk}','/','"), esc,
                format!("')) AND id='{pk}'"));
            lmgr.conn.exec(&q, false, false)?;
        }
        _ => {
            fn miss(b: bool, s: &'static str) -> &'static str { if b { s } else { "" } }
            logs::display(&lmgr.conn.log, LVL_MAJOR, LISTMGR_TAG, format!("WARNING: missing attribute(s) to delete entry from {DNAMES_TABLE}:{}{}{}",
                miss(a.is_none(), " attrs=NULL"), miss(a.map_or(false, |a| !a.has(ATTR_INDEX_PARENT_ID)), " parent"),
                miss(a.map_or(false, |a| !a.has(ATTR_INDEX_NAME)), " name")).as_bytes());
        }
    }
    Ok(())
}

/// ListMgr_Remove
pub fn remove(lmgr: &mut Lmgr, id: &EntryId, a: Option<&AttrSet>, last: bool) -> Result<(), i32> {
    let r = in_transaction(lmgr, "ListMgr_Remove", (192, 201, 0, 211), false, |l| remove_no_tx(l, id, a, last));
    if r.is_ok() {
        lmgr.nbop[crate::lmgr::OPIDX_RM] += 1;
    }
    r
}

/// ListMgr_Replace: the old entry removed, the new one inserted (updated
/// if it exists, with `update`), and the old one's children given the new
/// one as their parent, in one transaction
#[allow(clippy::too_many_arguments)]
pub fn replace(lmgr: &mut Lmgr, s: &Schema, old_id: &EntryId, old_attrs: &AttrSet, new_id: &EntryId,
               new_attrs: &AttrSet, src_is_last: bool, update: bool, numbers: bool) -> Result<(), i32> {
    in_transaction(lmgr, "ListMgr_Replace", (284, 290, 0, 316), false, |l| {
        remove_no_tx(l, old_id, Some(old_attrs), src_is_last)?;
        batch_insert_no_tx(l, s, std::slice::from_ref(new_id), std::slice::from_ref(new_attrs), update, numbers)?;
        let q = format!("UPDATE {DNAMES_TABLE} SET parent_id='{}' WHERE parent_id='{}'", id2pk(new_id), id2pk(old_id));
        l.conn.exec(q.as_bytes(), false, false).map(|_| ())
    })
}

/// The SOFT_RM columns of `m` (attrmask2fieldlist, T_SOFTRM)
pub(crate) fn softrm_fields(s: &Schema, out: &mut Vec<u8>, m: &AttrMask) {
    fieldlist(s, out, m, Table::Softrm, true);
}

/// The SOFT_RM values of `a` (attrset2valuelist, T_SOFTRM)
pub(crate) fn softrm_values(lmgr: &Lmgr, s: &Schema, out: &mut Vec<u8>, a: &AttrSet, numbers: bool) {
    valuelist(lmgr, s, out, a, Table::Softrm, true, numbers);
}

/// main_fields: whether `m` has attributes of the main table
pub fn has_main_fields(s: &Schema, m: &AttrMask) -> bool {
    !table_attrs(s, m, Table::Main).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dmask_like_c() {
        assert_eq!(dmask(&AttrMask { std: 0x12, status: 0, sm_info: 0x3 }), "0X12/0/0X3");
    }
}

// --- stripes (Lustre builds) ----------------------------------------------
// Translated from Robinhood's src/list_mgr/listmgr_stripe.c.

/// STRIPE_INFO_SET_VALUES
#[cfg(feature = "lustre")]
const STRIPE_INFO_SET_VALUES: &str = "validator=VALUES(validator),stripe_count=VALUES(stripe_count),\
    stripe_size=VALUES(stripe_size),pool_name=VALUES(pool_name)";

/// batch_insert_stripe_info: the stripe information and items of the
/// entries that have them; with `update_if_exists`, an entry's previous
/// items are deleted first
#[cfg(feature = "lustre")]
pub(crate) fn batch_insert_stripe_info(lmgr: &mut Lmgr, pks: &[String], validators: &[i32], attrs: &[&AttrSet],
                                       update_if_exists: bool) -> Result<(), i32> {
    if attrs.iter().any(|a| a.has(ATTR_INDEX_STRIPE_INFO)) {
        let mut req = format!("INSERT INTO {STRIPE_INFO_TABLE} (id,validator,stripe_count,stripe_size,pool_name) VALUES ")
            .into_bytes();
        let mut first = true;
        for (i, a) in attrs.iter().enumerate() {
            if !a.has(ATTR_INDEX_STRIPE_INFO) {
                continue;
            }
            let si = &a.stripe_info;
            req.extend_from_slice(&cat!(format!("{}('{}',{},{},{},'", if first { "" } else { "," }, pks[i],
                validators[i], si.stripe_count, si.stripe_size).as_bytes(), si.pool_name, b"')"));
            first = false;
        }
        if update_if_exists {
            req.extend_from_slice(format!(" ON DUPLICATE KEY UPDATE {STRIPE_INFO_SET_VALUES}").as_bytes());
        }
        if !first {
            lmgr.conn.exec(&req, false, false)?;
        }
    }
    if update_if_exists {
        for (i, a) in attrs.iter().enumerate() {
            if a.has(ATTR_INDEX_STRIPE_ITEMS) {
                lmgr.conn.exec(format!("DELETE FROM {STRIPE_ITEMS_TABLE} WHERE id='{}'", pks[i]).as_bytes(), false,
                               false)?;
            }
        }
    }
    if !attrs.iter().any(|a| a.has(ATTR_INDEX_STRIPE_ITEMS)) {
        return Ok(());
    }
    let mut req = format!("INSERT INTO {STRIPE_ITEMS_TABLE} (id,stripe_index,ostidx,details) VALUES ").into_bytes();
    let (mut total, mut first) = (0, true);
    for (i, a) in attrs.iter().enumerate() {
        if !a.has(ATTR_INDEX_STRIPE_ITEMS) {
            continue;
        }
        for (k, it) in a.stripe_items.iter().enumerate() {
            total += 1;
            // the 20 bytes from ost_gen: ost_gen, obj_id, obj_seq, as in
            // memory (get_stripe_info reads them back)
            let mut d = Vec::with_capacity(20);
            d.extend_from_slice(&it.ost_gen.to_le_bytes());
            d.extend_from_slice(&it.obj_id.to_le_bytes());
            d.extend_from_slice(&it.obj_seq.to_le_bytes());
            let hex: String = d.iter().map(|b| format!("{b:02x}")).collect();
            req.extend_from_slice(format!("{}('{}',{k},{},x'{hex}')", if first && k == 0 { "" } else { "," }, pks[i],
                it.ost_idx).as_bytes());
            first = false;
        }
    }
    if total > 0 {
        lmgr.conn.exec(&req, false, false)?;
    }
    Ok(())
}

/// The validator a stripe update records (HAVE_LLAPI_FSWAP_LAYOUTS: the
/// layout's, VALID_NOSTRIPE without one)
#[cfg(feature = "lustre")]
fn stripe_validator(a: &AttrSet) -> i32 {
    if a.has(ATTR_INDEX_STRIPE_INFO) { a.stripe_info.validator } else { -1 }
}

/// ListMgr_ChangeId: an entry moves to a new id (a migrated entry's new
/// FID), with all its rows and its children's names; the old rows win
/// over rows the new id already has
pub fn change_id(lmgr: &mut Lmgr, old: &EntryId, new: &EntryId) -> Result<(), i32> {
    if old == new {
        return Ok(());
    }
    let (oldpk, newpk) = (id2pk(old), id2pk(new));
    let mut tables = vec![MAIN_TABLE, ANNEX_TABLE, DNAMES_TABLE];
    if cfg!(feature = "lustre") {
        tables.extend([STRIPE_INFO_TABLE, STRIPE_ITEMS_TABLE]);
    }
    'retry: loop {
        let r = lmgr.begin();
        match lmgr.step(r, "ListMgr_ChangeId", 205) {
            Ok(()) => {}
            Err((_, true)) => continue,
            Err((rc, false)) => return Err(rc),
        }
        let mut reqs: Vec<(String, u32)> = Vec::new();
        // the new rows go, if old ones exist (ENTRIES last: the others go
        // by a join with its old row)
        for t in tables.iter().rev() {
            if *t == DNAMES_TABLE {
                continue;
            }
            reqs.push((format!("DELETE N FROM {t} N JOIN {MAIN_TABLE} O ON O.id='{oldpk}' WHERE N.id='{newpk}'"), 219));
        }
        for t in &tables {
            reqs.push((format!("UPDATE IGNORE {t} SET id='{newpk}' WHERE id='{oldpk}'"), 229));
            reqs.push((format!("DELETE FROM {t} WHERE id='{oldpk}'"), 236));
        }
        // its children's names (MySQL assigns left to right: the key from
        // the new parent id)
        reqs.push((format!("UPDATE IGNORE {DNAMES_TABLE} SET parent_id='{newpk}',pkn={HNAME_DEF} WHERE \
            parent_id='{oldpk}'"), 247));
        reqs.push((format!("DELETE FROM {DNAMES_TABLE} WHERE parent_id='{oldpk}'"), 255));
        for (q, line) in reqs {
            let r = lmgr.conn.exec(q.as_bytes(), false, false).map(|_| ());
            match lmgr.step(r, "ListMgr_ChangeId", line) {
                Ok(()) => {}
                Err((_, true)) => continue 'retry,
                Err((rc, false)) => {
                    lmgr.rollback();
                    return Err(rc);
                }
            }
        }
        let r = lmgr.commit();
        match lmgr.step(r, "ListMgr_ChangeId", 261) {
            Ok(()) => {
                lmgr.nbop[crate::lmgr::OPIDX_UPDATE] += 1;
                return Ok(());
            }
            Err((_, true)) => continue,
            Err((rc, false)) => return Err(rc),
        }
    }
}
