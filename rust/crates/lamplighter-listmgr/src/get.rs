// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/list_mgr/listmgr_get.c, listmgr_ns.c
// (ListMgr_GetChild), listmgr_common.c (attrmask2fieldlist,
// result2attrset) and src/robinhood/cmd_helpers.c (rbh_scrub) (Copyright
// (C) CEA/DAM, CeCILL-C).

//! Reading entries: one entry's attributes (ListMgr_Get), a directory's
//! children (ListMgr_GetChild), and walking directory trees
//! (rbh_scrub), as the read-only tools do.

use lamplighter_config::attrs::*;
use lamplighter_config::cat;
use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_FULL, LVL_MAJOR};
use lamplighter_config::smi::DbType;

use crate::attrset::{id2pk, pk2id, AttrSet};
use crate::filter::{self, field_type, FieldCount, Filter, AOF_LEADING_SEP, AOF_SKIP_NAME};
use crate::fsinfo::EntryId;
use crate::lmgr::Lmgr;
use crate::rc::*;
use crate::schema::*;
use crate::LISTMGR_TAG;

/// wagon_t: an entry id and its path
#[derive(Clone, Debug)]
pub struct Wagon {
    pub id: EntryId,
    pub fullname: Vec<u8>,
}

fn table_has(s: &Schema, t: Table, m: &AttrMask) -> bool {
    let mut cookie = -1;
    while let Some(i) = s.attr_index_iter(0, &mut cookie) {
        if mask_test(m, i) && s.match_table(t, i) {
            return true;
        }
    }
    false
}

/// attrmask2fieldlist: the fields of `mask` in table `t`; their number
fn fieldlist(s: &Schema, out: &mut Vec<u8>, mask: &AttrMask, t: Table, prefix: &str, leading: bool) -> usize {
    if !table_has(s, t, mask) {
        return 0;
    }
    let mut n = 0;
    let mut cookie = -1;
    while let Some(i) = s.attr_index_iter(0, &mut cookie) {
        if mask_test(mask, i) && s.match_table(t, i) {
            if leading || n > 0 {
                out.push(b',');
            }
            if is_funcattr(i) {
                // fullpath (one_path()): with lux-find (stage 3)
                panic!("function attribute in a field list");
            }
            out.extend_from_slice(format!("{prefix}{}", s.field_name(i)).as_bytes());
            n += 1;
        }
    }
    n
}

/// result2attrset: set the attributes of table `t` from a result row.
fn result2attrs(s: &Schema, log: &LogState, t: Table, row: &[Option<Vec<u8>>], a: &mut AttrSet, numbers: bool)
    -> Result<(), i32> {
    let mut n = 0;
    let mut cookie = -1;
    while let Some(i) = s.attr_index_iter(0, &mut cookie) {
        if !(a.has(i) && s.match_table(t, i)) {
            continue;
        }
        if log.debug_level >= LVL_FULL {
            let v = row.get(n).cloned().flatten().unwrap_or_else(|| b"<null>".to_vec());
            logs::display(log, LVL_FULL, LISTMGR_TAG, &cat!(format!("result[{n}]: {} = ", s.field_name(i)), v));
        }
        if n >= row.len() {
            return Err(DB_BUFFER_TOO_SMALL);
        }
        let Some(v) = &row[n] else {
            unset(&mut a.mask, i);
            n += 1;
            continue;
        };
        let v = lamplighter_config::cstr(v);
        set_value(s, a, i, v, numbers);
        n += 1;
    }
    Ok(())
}

fn unset(m: &mut AttrMask, i: u32) {
    if i & ATTR_INDEX_FLG_STATUS != 0 {
        m.status &= !(1 << (i & !ATTR_INDEX_FLG_STATUS));
    } else if i & ATTR_INDEX_FLG_SMINFO != 0 {
        m.sm_info &= !(1u64 << (i & !ATTR_INDEX_FLG_SMINFO));
    } else {
        m.std &= !(1 << i);
    }
}

fn set_value(s: &Schema, a: &mut AttrSet, i: u32, v: &[u8], numbers: bool) {
    use lamplighter_config::cvt;
    let u64v = || cvt::scan_u64(v).1;
    if is_status_field(i) {
        let k = (i & !ATTR_INDEX_FLG_STATUS) as usize;
        if a.status.len() <= k {
            a.status.resize(k + 1, None);
        }
        a.status[k] = Some(v.to_vec());
        return;
    }
    match i {
        ATTR_INDEX_NAME => a.name = v.to_vec(),
        ATTR_INDEX_UID | ATTR_INDEX_GID => {
            let o = if i == ATTR_INDEX_UID { &mut a.uid } else { &mut a.gid };
            if numbers && field_type(s, i) == DbType::UidGid {
                o.num = cvt::scan_int(v).1;
            } else {
                o.txt = v.to_vec();
            }
        }
        ATTR_INDEX_SIZE => a.size = u64v(),
        ATTR_INDEX_BLOCKS => a.blocks = u64v(),
        ATTR_INDEX_TYPE => a.type_ = v.to_vec(),
        ATTR_INDEX_CREATION_TIME => a.creation_time = u64v(),
        ATTR_INDEX_LAST_ACCESS => a.last_access = u64v(),
        ATTR_INDEX_LAST_MOD => a.last_mod = u64v(),
        ATTR_INDEX_LAST_MDCHANGE => a.last_mdchange = u64v(),
        ATTR_INDEX_NLINK => a.nlink = u64v(),
        ATTR_INDEX_MODE => a.mode = u64v() as u32,
        // other attributes are not read by the read-only tools yet
        _ => {}
    }
}

/// listmgr_get_by_pk, for attributes of ENTRIES, ANNEX_INFO and NAMES.
fn get_by_pk(lmgr: &mut Lmgr, s: &Schema, pk: &str, a: &mut AttrSet, numbers: bool) -> Result<(), i32> {
    let log = lmgr.conn.log.clone();
    let values_status = std::mem::take(&mut a.status);
    *a = AttrSet { mask: a.mask, ..AttrSet::default() };
    drop(values_status);
    // supported_bits_only: no generated, directory or stripe attribute here
    let mut cookie = -1;
    let mut supported = AttrMask::NULL;
    while let Some(i) = s.attr_index_iter(0, &mut cookie) {
        if is_main_field(i) || is_names_field(i) || is_annex_field(i) || is_stripe_field(i) || is_dirattr(i) {
            supported.set_index(i);
        }
    }
    a.mask = AttrMask { std: a.mask.std & supported.std, status: a.mask.status & supported.status,
                        sm_info: a.mask.sm_info & supported.sm_info };
    let mut req = b"SELECT ".to_vec();
    let mut from = b" FROM ".to_vec();
    let mut first: Option<&str> = None;
    let main = fieldlist(s, &mut req, &a.mask, Table::Main, "", false);
    if main > 0 {
        first = Some(MAIN_TABLE);
        from.extend_from_slice(MAIN_TABLE.as_bytes());
    }
    let annex = fieldlist(s, &mut req, &a.mask, Table::Annex, "", first.is_some());
    if annex > 0 {
        match first {
            Some(f) => from.extend_from_slice(format!(" LEFT JOIN ANNEX_INFO ON {f}.id=ANNEX_INFO.id").as_bytes()),
            None => {
                first = Some(ANNEX_TABLE);
                from.extend_from_slice(ANNEX_TABLE.as_bytes());
            }
        }
    }
    let names = fieldlist(s, &mut req, &a.mask, Table::Dnames, "", first.is_some());
    if names > 0 {
        match first {
            Some(f) => from.extend_from_slice(format!(" LEFT JOIN NAMES ON {f}.id=NAMES.id").as_bytes()),
            None => {
                first = Some(DNAMES_TABLE);
                from.extend_from_slice(DNAMES_TABLE.as_bytes());
            }
        }
    }
    let checkmain = main == 0;
    if let Some(f) = first {
        req.extend_from_slice(&from);
        req.extend_from_slice(format!(" WHERE {f}.id='{pk}' LIMIT 1").as_bytes());
        let mut res = lmgr.conn.exec(&req, true, false)?.expect("a result");
        match res.next_record(&log, main + annex + names)? {
            None => {
                let clean = |m: &mut u32, k: fn(u32) -> bool, flag: u32| {
                    for b in 0..32 {
                        if k(flag | b) {
                            *m &= !(1 << b);
                        }
                    }
                };
                clean(&mut a.mask.std, |i| is_main_field(i) || is_annex_field(i) || is_names_field(i), 0);
                a.mask.status = 0;
                a.mask.sm_info = 0;
                if !checkmain {
                    return Err(DB_NOT_EXISTS);
                }
            }
            Some(row) => {
                let mut shift = 0;
                if main > 0 {
                    result2attrs(s, &log, Table::Main, &row[shift..], a, numbers)?;
                    shift += main;
                }
                if annex > 0 {
                    result2attrs(s, &log, Table::Annex, &row[shift..], a, numbers)?;
                    shift += annex;
                }
                if names > 0 {
                    result2attrs(s, &log, Table::Dnames, &row[shift..], a, numbers)?;
                }
            }
        }
    }
    // POSIX builds: no stripe attributes
    a.mask.std &= !(mask(ATTR_INDEX_STRIPE_INFO) | mask(ATTR_INDEX_STRIPE_ITEMS));
    if checkmain {
        let q = format!("SELECT id FROM ENTRIES WHERE id='{pk}'");
        let mut res = lmgr.conn.exec(q.as_bytes(), true, false)?.expect("a result");
        if res.next_record(&log, 1)?.is_none() {
            return Err(DB_NOT_EXISTS);
        }
    }
    Ok(())
}

/// ListMgr_Get: the attributes of `a.mask`, read from the database.
pub fn get(lmgr: &mut Lmgr, s: &Schema, id: &EntryId, a: &mut AttrSet, numbers: bool) -> Result<(), i32> {
    let pk = id2pk(id);
    let want = a.mask;
    loop {
        a.mask = want;
        let r = get_by_pk(lmgr, s, &pk, a, numbers);
        let rc = r.err().unwrap_or(DB_SUCCESS);
        if !lmgr.delayed_retry(rc, "ListMgr_Get", 458) {
            return r;
        }
    }
}

/// ListMgr_GetChild (one parent): the children matching `filter`, with
/// the attributes of `mask` (and their names, for their paths).
pub fn get_child(lmgr: &mut Lmgr, s: &Schema, filter: &mut Filter, parent: &Wagon, mut mask: AttrMask, numbers: bool)
    -> Result<(Vec<Wagon>, Vec<AttrSet>), i32> {
    let log = lmgr.conn.log.clone();
    mask.set_index(ATTR_INDEX_NAME);
    let mut fields = Vec::new();
    let mut fcnt = FieldCount {
        nb_names: fieldlist(s, &mut fields, &mask, Table::Dnames, "NAMES.", true) as i32,
        ..FieldCount::default()
    };
    fcnt.nb_main = fieldlist(s, &mut fields, &mask, Table::Main, "ENTRIES.", true) as i32;
    fcnt.nb_annex = fieldlist(s, &mut fields, &mask, Table::Annex, "ANNEX_INFO.", true) as i32;
    let field_cnt = fcnt;
    let mut where_ = format!("NAMES.parent_id='{}'", id2pk(&parent.id)).into_bytes();
    let mut filter_cnt = FieldCount::default();
    if !filter.is_empty() {
        if filter.items.iter().any(|i| is_dirattr(i.index)) {
            logs::display(&log, LVL_MAJOR, LISTMGR_TAG, b"Directory filter not supported in ListMgr_GetChild()");
            return Err(DB_NOT_SUPPORTED);
        }
        filter::filter_where(s, &lmgr.conn, filter, &mut filter_cnt, &mut where_, AOF_LEADING_SEP | AOF_SKIP_NAME, numbers);
    }
    let mut from = DNAMES_TABLE.as_bytes().to_vec();
    filter_cnt.nb_main += field_cnt.nb_main;
    filter_cnt.nb_annex += field_cnt.nb_annex;
    filter_cnt.nb_names += field_cnt.nb_names;
    let (_, distinct) = filter::filter_from(&filter_cnt, &mut from, Some(DNAMES_TABLE), AOF_LEADING_SEP | AOF_SKIP_NAME);
    let mut req = if distinct { b"SELECT DISTINCT(NAMES.id) as id".to_vec() } else { b"SELECT NAMES.id as id".to_vec() };
    req.extend_from_slice(&fields);
    req.extend_from_slice(b" FROM ");
    req.extend_from_slice(&from);
    req.extend_from_slice(b" WHERE ");
    req.extend_from_slice(&where_);
    let mut res = loop {
        let r = lmgr.conn.exec(&req, true, false);
        let rc = r.as_ref().err().copied().unwrap_or(DB_SUCCESS);
        if !lmgr.delayed_retry(rc, "ListMgr_GetChild", 188) {
            break r?.expect("a result");
        }
    };
    let count = res.num_rows();
    let (mut ids, mut attrs) = (Vec::new(), Vec::new());
    for _ in 0..count {
        let Some(row) = res.next_record(&log, 128)? else { return Err(DB_END_OF_LIST) };
        let id = row.first().cloned().flatten().and_then(|pk| pk2id(&pk)).unwrap_or_default();
        let mut a = AttrSet { mask, ..AttrSet::default() };
        let mut shift = 1;
        for (t, n) in [(Table::Dnames, field_cnt.nb_names), (Table::Main, field_cnt.nb_main), (Table::Annex, field_cnt.nb_annex)] {
            if n > 0 {
                result2attrs(s, &log, t, &row[shift..], &mut a, numbers)?;
                shift += n as usize;
            }
        }
        ids.push(Wagon { id, fullname: cat!(parent.fullname, b"/", a.name) });
        attrs.push(a);
    }
    Ok((ids, attrs))
}

/// rbh_scrub: walk the directory trees under `roots`, depth first, calling
/// `cb` on each set of subdirectories found. Returns the last callback
/// error (a listing error stops the walk without being returned, as in C).
pub fn scrub(lmgr: &mut Lmgr, s: &Schema, roots: &[Wagon], mask: AttrMask, numbers: bool,
             cb: &mut dyn FnMut(&mut Lmgr, &[Wagon]) -> i32) -> i32 {
    let log = lmgr.conn.log.clone();
    let mut filter = Filter::default();
    let _ = filter.add(&log, ATTR_INDEX_TYPE, filter::Cmp::Equal, filter::FValue::Str(Some(b"dir".to_vec())), 0);
    let mut stack: std::collections::VecDeque<Wagon> = roots.iter().cloned().collect();
    let mut last_err = 0;
    while let Some(dir) = stack.pop_front() {
        let (children, _attrs) = match get_child(lmgr, s, &mut filter, &dir, mask, numbers) {
            Ok(x) => x,
            Err(rc) => {
                logs::display(&log, LVL_CRIT, "Scrubber", format!("ListMgr_GetChild() terminated with error {rc}").as_bytes());
                break;
            }
        };
        let rc = cb(lmgr, &children);
        if rc != 0 {
            last_err = rc;
        }
        for c in children.into_iter().rev() {
            stack.push_front(c);
        }
    }
    last_err
}
