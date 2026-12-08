// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/list_mgr/listmgr_remove.c (mass
// removals and soft removals) (Copyright (C) CEA/DAM, CeCILL-C).

//! Removals by filter (ListMgr_MassRemove, ListMgr_MassSoftRemove), and
//! soft removal: entries moved to SOFT_RM (ListMgr_SoftRemove), and
//! discarded from it (ListMgr_SoftRemove_Discard). Stage 5a.

use lamplighter_config::attrs::*;
use lamplighter_config::cat;
use lamplighter_config::logs::{self, LVL_CRIT, LVL_DEBUG, LVL_EVENT, LVL_MAJOR};

use crate::attrset::{id2pk, merge, pk2id, AttrSet};
use crate::filter::{filter2str, filter_from, filter_where, FTable, FieldCount, Filter, AOF_SKIP_NAME};
use crate::fsinfo::EntryId;
use crate::get::{fieldlist, fullpath_db2attr, get, result2attrs, unset};
use crate::lmgr::Lmgr;
use crate::rc::*;
use crate::schema::*;
use crate::write::{remove_no_tx, remove_single, softrm_fields, softrm_values};
use crate::LISTMGR_TAG;

/// RBH_PATH_MAX
const PATH_MAX: usize = 4096;

fn log(lmgr: &Lmgr, level: i32, msg: &[u8]) {
    logs::display(&lmgr.conn.log, level, LISTMGR_TAG, msg);
}

/// clean_names: DELETE FROM NAMES with the filter's conditions on names;
/// the number of those conditions (set even when the query fails).
fn clean_names(lmgr: &mut Lmgr, s: &Schema, f: &mut Filter, nb_names: &mut i32, numbers: bool) -> Result<(), i32> {
    let mut req = format!("DELETE FROM {DNAMES_TABLE} WHERE ").into_bytes();
    *nb_names = filter2str(s, &lmgr.conn, &mut req, f, FTable::Dnames, 0, numbers);
    if *nb_names == 0 {
        return Ok(());
    }
    log(lmgr, LVL_DEBUG, format!("Direct deletion in {DNAMES_TABLE} table").as_bytes());
    lmgr.conn.exec(&req, false, false).map(|_| ())
}

/// listmgr_rm_all: every table but SOFT_RM
fn rm_all(lmgr: &mut Lmgr) -> Result<(), i32> {
    let mut tables = Vec::new();
    if cfg!(feature = "lustre") {
        tables.push(STRIPE_ITEMS_TABLE);
        tables.push(STRIPE_INFO_TABLE);
    }
    tables.extend([ANNEX_TABLE, MAIN_TABLE, DNAMES_TABLE]);
    for t in tables {
        lmgr.conn.exec(format!("DELETE FROM {t}").as_bytes(), false, false)?;
    }
    Ok(())
}

/// snprintf(buf, RBH_PATH_MAX, ...): at most RBH_PATH_MAX - 1 bytes
fn path_max(mut v: Vec<u8>) -> Vec<u8> {
    v.truncate(PATH_MAX - 1);
    v
}

/// set_fullpath: <parent path>/<name>, or <parent pk>/<name> when the
/// parent's path is unknown
fn set_fullpath(lmgr: &mut Lmgr, s: &Schema, a: &mut AttrSet, numbers: bool) {
    if a.has(ATTR_INDEX_FULLPATH) || !a.has(ATTR_INDEX_PARENT_ID) || !a.has(ATTR_INDEX_NAME) {
        return;
    }
    let mut dir = AttrSet::default();
    dir.mask.set_index(ATTR_INDEX_FULLPATH);
    let name = lamplighter_config::cstr(&a.name).to_vec();
    if get(lmgr, s, &a.parent_id, &mut dir, numbers).is_ok() && dir.has(ATTR_INDEX_FULLPATH) {
        let full = cat!(dir.fullpath, b"/", name);
        // snprintf's return value: the length it would have printed
        if full.len() > PATH_MAX {
            log(lmgr, LVL_EVENT, &cat!(b"path truncated: ", dir.fullpath, b"/", name));
        }
        a.fullpath = path_max(full);
    } else {
        let tmp = path_max(cat!(id2pk(&a.parent_id).as_bytes(), b"/", name));
        a.fullpath = fullpath_db2attr(s, &lmgr.conn.log, &tmp);
    }
    a.mask.set_index(ATTR_INDEX_FULLPATH);
}

/// listmgr_softrm_single: insert one entry into SOFT_RM
fn softrm_single(lmgr: &mut Lmgr, s: &Schema, id: &EntryId, a: &mut AttrSet, numbers: bool) -> Result<(), i32> {
    if !a.has(ATTR_INDEX_RM_TIME) {
        log(lmgr, LVL_CRIT, b"Error: rm_time attr is supposed to be set in listmgr_softrm_single()");
    }
    set_fullpath(lmgr, s, a, numbers);
    let full = a.has(ATTR_INDEX_FULLPATH);
    let mut req = if full {
        format!("INSERT INTO {SOFT_RM_TABLE}(id")
    } else {
        format!("INSERT IGNORE INTO {SOFT_RM_TABLE}(id")
    }
    .into_bytes();
    let m = AttrMask {
        std: s.softrm_attr_set.std & a.mask.std,
        status: s.softrm_attr_set.status & a.mask.status,
        sm_info: s.softrm_attr_set.sm_info & a.mask.sm_info,
    };
    softrm_fields(s, &mut req, &m);
    req.extend_from_slice(format!(") VALUES ('{}'", id2pk(id)).as_bytes());
    softrm_values(lmgr, s, &mut req, a, numbers);
    req.push(b')');
    if full {
        req.extend_from_slice(b" ON DUPLICATE KEY UPDATE fullpath=VALUES(fullpath)");
    }
    let r = lmgr.conn.exec(&req, false, false).map(|_| ());
    if let Err(rc) = r {
        let e = lmgr.conn.error();
        log(lmgr, LVL_CRIT, &cat!(b"DB query failed in listmgr_softrm_single line 363: query=\"", req,
            format!("\", code={rc}: ").as_bytes(), e));
    }
    r
}

/// nb_field_tables
fn nb_field_tables(c: &FieldCount) -> i32 {
    [c.nb_main, c.nb_annex, c.nb_stripe_items, c.nb_names, c.nb_stripe_info].iter().filter(|&&n| n != 0).count() as i32
}

/// create_tmp_table_rm. `where_` gets the condition on remaining names,
/// as in C (the direct deletion that follows uses it too).
#[allow(clippy::too_many_arguments)]
fn create_tmp_table_rm(lmgr: &mut Lmgr, s: &Schema, f: &Filter, counts: &FieldCount, tmp: &str, soft_rm: bool,
                       query_tab: &str, from: &[u8], filter_names: &[u8], where_: &mut Vec<u8>, distinct: bool)
    -> Result<(), i32> {
    log(lmgr, LVL_DEBUG, b"Creating temporary table");
    let mut req = format!("CREATE TEMPORARY TABLE {tmp} AS ").into_bytes();
    let soft = s.softrm_attr_set;
    if soft_rm {
        if f.items.iter().any(|i| i.index == ATTR_INDEX_FULLPATH) {
            req.extend_from_slice(format!("SELECT {MAIN_TABLE}.id").as_bytes());
            fieldlist(s, &mut req, &soft, Table::Main, &format!("{MAIN_TABLE}."), true);
            fieldlist(s, &mut req, &soft, Table::Annex, &format!("{ANNEX_TABLE}."), true);
            // the path, named fullpath: the HAVING clause and the
            // temporary table's readers use that name (C left the column
            // unnamed, and MariaDB answered "Unknown column 'fullpath'":
            // no soft removal by path with another condition. Fixed.)
            let mut names = Vec::new();
            fieldlist(s, &mut names, &soft, Table::Dnames, &format!("{DNAMES_TABLE}."), true);
            let path = format!("{THIS_PATH_FUNC}({DNAMES_TABLE}.parent_id,{DNAMES_TABLE}.name)");
            let names = String::from_utf8_lossy(&names).replace(&path, &format!("{path} AS fullpath"));
            req.extend_from_slice(names.as_bytes());
            req.extend_from_slice(&cat!(b",SUM(", filter_names, format!(") AS rmcnt,COUNT(*) AS tot FROM {MAIN_TABLE} \
                LEFT JOIN {DNAMES_TABLE} ON {MAIN_TABLE}.id={DNAMES_TABLE}.id LEFT JOIN {ANNEX_TABLE} ON \
                {MAIN_TABLE}.id={ANNEX_TABLE}.id WHERE ").as_bytes(), where_,
                format!(" GROUP BY {MAIN_TABLE}.id HAVING rmcnt=tot OR fullpath is NULL").as_bytes()));
        } else {
            req.extend_from_slice(format!("SELECT {MAIN_TABLE}.id,{ONE_PATH_FUNC}({MAIN_TABLE}.id) AS fullpath")
                .as_bytes());
            fieldlist(s, &mut req, &soft, Table::Main, &format!("{MAIN_TABLE}."), true);
            fieldlist(s, &mut req, &soft, Table::Annex, &format!("{ANNEX_TABLE}."), true);
            req.extend_from_slice(&cat!(format!(" FROM {MAIN_TABLE} LEFT JOIN {ANNEX_TABLE} ON \
                {MAIN_TABLE}.id={ANNEX_TABLE}.id WHERE ").as_bytes(), where_));
        }
    } else {
        if counts.nb_names > 0 {
            where_.extend_from_slice(
                format!(" AND {query_tab}.id NOT IN (SELECT DISTINCT(id) FROM {DNAMES_TABLE})").as_bytes());
        }
        let sel = if distinct { format!("SELECT DISTINCT({query_tab}.id) FROM ") } else { format!("SELECT {query_tab}.id FROM ") };
        req.extend_from_slice(&cat!(sel.as_bytes(), from, b" WHERE ", where_));
    }
    lmgr.conn.exec(&req, false, false).map(|_| ())
}

/// The removal callback (rm_cb_func_t)
pub type RmCallback<'a> = &'a mut dyn FnMut(&EntryId);

/// listmgr_mass_remove_no_tx
#[allow(clippy::too_many_arguments)]
fn mass_remove_no_tx(lmgr: &mut Lmgr, s: &Schema, f: Option<&mut Filter>, soft_rm: bool, rm_time: i64,
                     cb: &mut Option<RmCallback>, rm_count: &mut u32, numbers: bool) -> Result<(), i32> {
    let mut mask_no_rmtime = s.softrm_attr_set;
    unset(&mut mask_no_rmtime, ATTR_INDEX_RM_TIME);
    // no filter: every entry. A soft removal moves each one to SOFT_RM as
    // a full scan's removal does (its absolute path, its callback), with a
    // condition that matches all, then empties the tables. (C sent an
    // unfinished `INSERT IGNORE INTO SOFT_RM(...)` that MariaDB rejected:
    // the removal was rolled back. Fixed.)
    let mut all = Filter::default();
    let (f, no_filter) = match f {
        Some(f) if !f.is_empty() => (f, false),
        _ => {
            log(lmgr, LVL_EVENT, b"No filter is specified: removing entries from all tables.");
            if !soft_rm {
                return rm_all(lmgr);
            }
            (&mut all, true)
        }
    };
    let mut counts = FieldCount::default();
    let mut filter_names: Option<Vec<u8>> = None;
    if !soft_rm {
        clean_names(lmgr, s, f, &mut counts.nb_names, numbers)?;
    } else {
        let mut fn_ = Vec::new();
        counts.nb_names = filter2str(s, &lmgr.conn, &mut fn_, f, FTable::Dnames, 0, numbers);
        filter_names = Some(fn_);
    }
    let mut where_ = Vec::new();
    if no_filter {
        where_.extend_from_slice(b"1");
        counts.nb_main = 1;
    } else if filter_where(s, &lmgr.conn, f, &mut counts, &mut where_, AOF_SKIP_NAME, numbers) == 0 {
        if counts.nb_names == 0 {
            log(lmgr, LVL_CRIT, b"How come empty filter has not been detected?!");
            return Err(DB_REQUEST_FAILED);
        }
        // the filter is on names only
        if soft_rm {
            clean_names(lmgr, s, f, &mut counts.nb_names, numbers)?;
        }
        return Ok(());
    }
    let mut from = Vec::new();
    let (query_tab, distinct) = filter_from(&counts, &mut from, None, AOF_SKIP_NAME);
    let Some(query_tab) = query_tab.filter(|_| !from.is_empty()) else {
        log(lmgr, LVL_CRIT, format!("Error: unexpected case: filters= {MAIN_TABLE}:{}, {ANNEX_TABLE}:{}, \
            {DNAMES_TABLE}: {},{STRIPE_ITEMS_TABLE}:{}, {STRIPE_INFO_TABLE}:{}", counts.nb_main, counts.nb_annex,
            counts.nb_names, counts.nb_stripe_items, counts.nb_stripe_info).as_bytes());
        return Err(DB_REQUEST_FAILED);
    };
    // SAFETY: getpid and pthread_self have no preconditions.
    let tmp = unsafe { format!("TMP_TABLE_{}_{}", libc::getpid() as u32, libc::pthread_self() as u32) };
    create_tmp_table_rm(lmgr, s, f, &counts, &tmp, soft_rm, query_tab, &from,
        filter_names.as_deref().unwrap_or(b""), &mut where_, distinct)?;

    // a filter on a single table: delete in it directly (not in
    // STRIPE_ITEMS, which the conditions cannot select)
    let mut direct_del = false;
    if nb_field_tables(&counts) == 1 && query_tab != STRIPE_ITEMS_TABLE {
        log(lmgr, LVL_DEBUG, format!("Direct deletion in {query_tab} table").as_bytes());
        direct_del = true;
        let req = cat!(format!("DELETE FROM {query_tab} WHERE ").as_bytes(), where_);
        lmgr.conn.exec(&req, false, false)?;
    }

    log(lmgr, LVL_DEBUG, format!("Starting indirect removal (soft_rm={})", soft_rm as i32).as_bytes());
    let mut nb = 1;
    let req = if soft_rm {
        let mut r = b"SELECT id".to_vec();
        nb += fieldlist(s, &mut r, &mask_no_rmtime, Table::TmpSoftrm, "", true);
        r.extend_from_slice(format!(" FROM {tmp} ORDER BY CHAR_LENGTH(fullpath) DESC").as_bytes());
        r
    } else {
        format!("SELECT id FROM {tmp}").into_bytes()
    };
    let log_state = lmgr.conn.log.clone();
    let mut res = lmgr.conn.exec(&req, true, false)?.expect("a result");
    log(lmgr, LVL_DEBUG, format!("{} identifiers to be removed from all tables", res.num_rows() as i32).as_bytes());
    *rm_count = 0;
    loop {
        let row = match res.next_record(&log_state, nb) {
            Ok(Some(row)) => row,
            Ok(None) => break,
            Err(rc) => return Err(rc),
        };
        let Some(raw) = row.first().cloned().flatten() else { break };
        // parse_entry_id: sscanf("%s"), then pk2entry_id
        let word: Vec<u8> = raw.iter().copied().skip_while(|c| c.is_ascii_whitespace())
            .take_while(|c| !c.is_ascii_whitespace()).collect();
        if word.is_empty() {
            log(lmgr, LVL_MAJOR, &cat!(b"Unexpected format for database key: '", raw, b"'"));
            return Err(DB_INVALID_ARG);
        }
        let Some(id) = pk2id(&word) else {
            log(lmgr, LVL_MAJOR, &cat!(b"Unexpected format for database key: '", word, b"'"));
            return Err(DB_INVALID_ARG);
        };
        let pk = String::from_utf8_lossy(&word).into_owned();
        if soft_rm {
            let mut old = AttrSet { mask: mask_no_rmtime, ..AttrSet::default() };
            result2attrs(s, &log_state, Table::TmpSoftrm, &row[1..], &mut old, numbers)?;
            old.mask.set_index(ATTR_INDEX_RM_TIME);
            old.rm_time = rm_time as u32;
            softrm_single(lmgr, s, &id, &mut old, numbers)?;
        }
        remove_single(lmgr, &pk, if direct_del { query_tab } else { "" })?;
        if let Some(cb) = cb.as_mut() {
            cb(&id);
        }
        *rm_count += 1;
    }
    drop(res);
    log(lmgr, LVL_DEBUG, format!("End of indirect removal: {} identifiers removed", rm_count).as_bytes());
    // db_drop_component (MySQL >= 5.0.32)
    lmgr.conn.exec(format!("DROP TABLE IF EXISTS {tmp} ").as_bytes(), false, false)?;
    if no_filter {
        return rm_all(lmgr);
    }
    if soft_rm {
        clean_names(lmgr, s, f, &mut counts.nb_names, numbers)?;
    }
    Ok(())
}

/// listmgr_mass_remove: in one transaction
fn mass_remove(lmgr: &mut Lmgr, s: &Schema, mut f: Option<&mut Filter>, soft_rm: bool, rm_time: i64,
               mut cb: Option<RmCallback>, numbers: bool) -> Result<(), i32> {
    let func = "listmgr_mass_remove";
    loop {
        let r = lmgr.begin();
        match lmgr.step(r, func, 716) {
            Ok(()) => {}
            Err((_, true)) => continue,
            Err((rc, false)) => return Err(rc),
        }
        let mut count = 0;
        let r = mass_remove_no_tx(lmgr, s, f.as_deref_mut(), soft_rm, rm_time, &mut cb, &mut count, numbers);
        match lmgr.step(r, func, 723) {
            Ok(()) => {}
            Err((_, true)) => continue,
            Err((rc, false)) => {
                lmgr.rollback();
                return Err(rc);
            }
        }
        let r = lmgr.commit();
        match lmgr.step(r, func, 729) {
            Err((_, true)) => continue,
            Err((rc, false)) => return Err(rc),
            Ok(()) => {
                lmgr.nbop[crate::lmgr::OPIDX_RM] += count;
                return Ok(());
            }
        }
    }
}

/// ListMgr_MassRemove
pub fn mass_remove_entries(lmgr: &mut Lmgr, s: &Schema, f: Option<&mut Filter>, cb: Option<RmCallback>, numbers: bool)
    -> Result<(), i32> {
    mass_remove(lmgr, s, f, false, 0, cb, numbers)
}

/// ListMgr_MassSoftRemove
pub fn mass_soft_remove(lmgr: &mut Lmgr, s: &Schema, f: Option<&mut Filter>, rm_time: i64, cb: Option<RmCallback>,
                        numbers: bool) -> Result<(), i32> {
    mass_remove(lmgr, s, f, true, rm_time, cb, numbers)
}

/// ListMgr_SoftRemove: move an entry to SOFT_RM, with the attributes of
/// `old` and those the database has.
pub fn soft_remove(lmgr: &mut Lmgr, s: &Schema, id: &EntryId, old: &AttrSet, numbers: bool) -> Result<(), i32> {
    let mut all = AttrSet { mask: s.softrm_attr_set, ..AttrSet::default() };
    unset(&mut all.mask, ATTR_INDEX_RM_TIME);
    all.mask = AttrMask {
        std: all.mask.std & !old.mask.std,
        status: all.mask.status & !old.mask.status,
        sm_info: all.mask.sm_info & !old.mask.sm_info,
    };
    // needed to remove the name
    if !all.has(ATTR_INDEX_PARENT_ID) || !all.has(ATTR_INDEX_NAME) {
        all.mask.set_index(ATTR_INDEX_PARENT_ID);
        all.mask.set_index(ATTR_INDEX_NAME);
    }
    if all.mask != AttrMask::NULL && get(lmgr, s, id, &mut all, numbers).is_err() {
        all.mask = AttrMask::NULL;
    }
    merge(s, &mut all, old, true);
    if !all.has(ATTR_INDEX_RM_TIME) {
        all.mask.set_index(ATTR_INDEX_RM_TIME);
        // SAFETY: time(NULL) has no preconditions.
        all.rm_time = unsafe { libc::time(std::ptr::null_mut()) } as u32;
    }
    let func = "ListMgr_SoftRemove";
    loop {
        let r = lmgr.begin();
        match lmgr.step(r, func, 801) {
            Ok(()) => {}
            Err((_, true)) => continue,
            Err((rc, false)) => return Err(rc),
        }
        let r = softrm_single(lmgr, s, id, &mut all, numbers);
        match lmgr.step(r, func, 808) {
            Ok(()) => {}
            Err((_, true)) => continue,
            Err((rc, false)) => {
                lmgr.rollback();
                return Err(rc);
            }
        }
        let r = remove_no_tx(lmgr, id, Some(&all), true);
        match lmgr.step(r, func, 818) {
            Ok(()) => {}
            Err((_, true)) => continue,
            Err((rc, false)) if rc != DB_NOT_EXISTS => {
                lmgr.rollback();
                return Err(rc);
            }
            Err(_) => {}
        }
        let r = lmgr.commit();
        match lmgr.step(r, func, 828) {
            Err((_, true)) => continue,
            Err((rc, false)) => return Err(rc),
            Ok(()) => {
                lmgr.nbop[crate::lmgr::OPIDX_RM] += 1;
                return Ok(());
            }
        }
    }
}

/// ListMgr_SoftRemove_Discard: the entry, by its database key. (C named
/// it with DFID_NOBRACE, which is the key of a Lustre build only: in a
/// POSIX build, "<fs_key>/<inode>" in hex and decimal never matched a key
/// "<fs_key>:<inode>" in hex, and nothing was removed. Fixed.)
pub fn soft_remove_discard(lmgr: &mut Lmgr, id: &EntryId) -> Result<(), i32> {
    let req = format!("DELETE FROM {SOFT_RM_TABLE} WHERE id='{}'", id2pk(id));
    loop {
        let r = lmgr.conn.exec(req.as_bytes(), false, false).map(|_| ());
        let rc = r.err().unwrap_or(DB_SUCCESS);
        if !lmgr.delayed_retry(rc, "ListMgr_SoftRemove_Discard", 1059) {
            return r;
        }
    }
}
