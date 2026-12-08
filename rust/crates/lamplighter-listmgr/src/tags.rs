// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/list_mgr/listmgr_tags.c (Copyright (C)
// CEA/DAM, CeCILL-C).

//! Tags (stage 5a): a table TAG_<name> of entry ids, from which entries
//! are removed as they are tagged; the entries left are the untagged ones.
//! lamplighter-diff uses them to find the entries a scan did not see.

use crate::filter::{filter_from, filter_where, FieldCount, Filter};
use crate::get::{Iter, IterOpt};
use crate::attrset::id2pk;
use crate::fsinfo::EntryId;
use crate::lmgr::Lmgr;
use crate::schema::MAIN_TABLE;
use lamplighter_config::attrs::AttrMask;
use lamplighter_config::cat;

/// PK_TYPE (PK_LEN and DB_FID_LEN are both 64)
const PK_TYPE: &str = "VARBINARY(64)";

/// begin, one query, commit, with C's retries; a rollback on a failed
/// query. (ListMgr_TagEntry left its transaction open instead, so later
/// writes of the session joined it. Fixed.)
fn one_query_tx(lmgr: &mut Lmgr, func: &'static str, lines: (u32, u32, u32), req: &[u8]) -> Result<(), i32> {
    loop {
        let r = lmgr.begin();
        match lmgr.step(r, func, lines.0) {
            Ok(()) => {}
            Err((_, true)) => continue,
            Err((rc, false)) => return Err(rc),
        }
        let r = lmgr.conn.exec(req, false, false).map(|_| ());
        match lmgr.step(r, func, lines.1) {
            Ok(()) => {}
            Err((_, true)) => continue,
            Err((rc, false)) => {
                lmgr.rollback();
                return Err(rc);
            }
        }
        let r = lmgr.commit();
        match lmgr.step(r, func, lines.2) {
            Err((_, true)) => continue,
            Err((rc, false)) => return Err(rc),
            Ok(()) => return Ok(()),
        }
    }
}

/// ListMgr_CreateTag: TAG_<name> with the ids of the entries matching
/// `filter` (all entries without one). With `reset`, an existing table is
/// replaced; without, it is an error. (C ignored `reset`, a TODO: an
/// existing table was always an error. Fixed.)
pub fn create_tag(lmgr: &mut Lmgr, s: &crate::schema::Schema, name: &str, filter: Option<&mut Filter>, reset: bool,
                  numbers: bool) -> Result<(), i32> {
    if reset {
        destroy_tag(lmgr, name)?;
    }
    let mut req = format!("CREATE TABLE TAG_{name} (id {PK_TYPE} PRIMARY KEY) AS ").into_bytes();
    match filter {
        Some(f) if !f.is_empty() => {
            let mut counts = FieldCount::default();
            let mut where_ = Vec::new();
            filter_where(s, &lmgr.conn, f, &mut counts, &mut where_, 0, numbers);
            let tables = [counts.nb_main, counts.nb_annex, counts.nb_names, counts.nb_stripe_info,
                counts.nb_stripe_items].iter().filter(|&&n| n != 0).count();
            if tables == 0 {
                req.extend_from_slice(format!("SELECT id FROM {MAIN_TABLE}").as_bytes());
            } else {
                let mut from = Vec::new();
                let (qt, distinct) = filter_from(&counts, &mut from, None, 0);
                let qt = qt.unwrap_or("");
                if distinct {
                    req.extend_from_slice(format!("SELECT DISTINCT({qt}.id) AS id").as_bytes());
                } else {
                    req.extend_from_slice(format!("SELECT {qt}.id AS id").as_bytes());
                }
                req.extend_from_slice(&cat!(b" FROM ", from, b" WHERE ", where_));
            }
        }
        _ => req.extend_from_slice(format!("SELECT id FROM {MAIN_TABLE}").as_bytes()),
    }
    one_query_tx(lmgr, "ListMgr_CreateTag", (83, 90, 98), &req)
}

/// ListMgr_DestroyTag (db_drop_component)
pub fn destroy_tag(lmgr: &mut Lmgr, name: &str) -> Result<(), i32> {
    lmgr.conn.exec(format!("DROP TABLE IF EXISTS TAG_{name} ").as_bytes(), false, false).map(|_| ())
}

/// ListMgr_TagEntry: remove the entry from TAG_<name>
pub fn tag_entry(lmgr: &mut Lmgr, name: &str, id: &EntryId) -> Result<(), i32> {
    let req = format!("DELETE FROM TAG_{name} WHERE id='{}'", id2pk(id));
    one_query_tx(lmgr, "ListMgr_TagEntry", (136, 147, 153), req.as_bytes())
}

/// ListMgr_ListUntagged: the entries left in TAG_<name>, with the
/// attributes of `mask`
pub fn list_untagged(lmgr: &mut Lmgr, name: &str, opt: Option<IterOpt>, mask: AttrMask) -> Result<Iter, i32> {
    let mut req = format!("SELECT id FROM TAG_{name}");
    if let Some(o) = opt.filter(|o| o.list_count_max > 0) {
        req.push_str(&format!(" LIMIT {}", o.list_count_max));
    }
    loop {
        match lmgr.conn.exec(req.as_bytes(), true, false) {
            Ok(res) => {
                let rc = crate::rc::DB_SUCCESS;
                lmgr.delayed_retry(rc, "ListMgr_ListUntagged", 192);
                return Ok(Iter::from_result(res.expect("a result"), mask, opt));
            }
            Err(rc) => {
                if !lmgr.delayed_retry(rc, "ListMgr_ListUntagged", 192) {
                    return Err(rc);
                }
            }
        }
    }
}
