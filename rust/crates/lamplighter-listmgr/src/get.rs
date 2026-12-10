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
use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_EVENT, LVL_FULL, LVL_MAJOR, LVL_VERB};
use lamplighter_config::smi::DbType;

use crate::attrset::{id2pk, pk2id, AttrSet, StripeInfo, StripeItem};
use crate::filter::{self, field_type, FieldCount, Filter, AOF_LEADING_SEP, AOF_SKIP_NAME};
use crate::report::Sort;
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
pub(crate) fn fieldlist(s: &Schema, out: &mut Vec<u8>, mask: &AttrMask, t: Table, prefix: &str, leading: bool) -> usize {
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
            if is_funcattr(i) && t != Table::Softrm && t != Table::TmpSoftrm {
                // print_func_call: fullpath is this_path(parent_id, name)
                out.extend_from_slice(format!("{THIS_PATH_FUNC}({prefix}parent_id,{prefix}name)").as_bytes());
            } else {
                out.extend_from_slice(format!("{prefix}{}", s.field_name(i)).as_bytes());
            }
            n += 1;
        }
    }
    n
}

/// result2attrset: set the attributes of table `t` from a result row.
pub(crate) fn result2attrs(s: &Schema, log: &LogState, t: Table, row: &[Option<Vec<u8>>], a: &mut AttrSet, numbers: bool)
    -> Result<(), i32> {
    let mut n = 0;
    let mut cookie = -1;
    while let Some(i) = s.attr_index_iter(0, &mut cookie) {
        if !(a.has(i) && s.match_table(t, i)) {
            continue;
        }
        if log.debug_level() >= LVL_FULL {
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
        if i == ATTR_INDEX_FULLPATH && t == Table::Softrm {
            // (SOFT_RM holds absolute paths)
            a.fullpath = v.to_vec();
        } else {
            set_value(s, log, a, i, v, numbers);
        }
        n += 1;
    }
    Ok(())
}

pub(crate) fn unset(m: &mut AttrMask, i: u32) {
    if i & ATTR_INDEX_FLG_STATUS != 0 {
        m.status &= !(1 << (i & !ATTR_INDEX_FLG_STATUS));
    } else if i & ATTR_INDEX_FLG_SMINFO != 0 {
        m.sm_info &= !(1u64 << (i & !ATTR_INDEX_FLG_SMINFO));
    } else {
        m.std &= !(1 << i);
    }
}

/// fullpath_db2attr: "<root pk>/<relative path>" to an absolute path
pub fn fullpath_db2attr(s: &Schema, log: &LogState, db: &[u8]) -> Vec<u8> {
    let root_pk = id2pk(&s.root_id);
    let c = match db.iter().position(|&c| c == b'/') {
        None => {
            logs::display(log, LVL_MAJOR, LISTMGR_TAG, &cat!(b"Unexpected path format from DB: '", db, b"'"));
            db
        }
        Some(slash) => {
            if &db[..slash] != root_pk.as_bytes() {
                logs::display(log, LVL_EVENT, LISTMGR_TAG, &cat!(b"Entry has incomplete path in DB: parent_id='",
                    &db[..slash], b"', relative_path='", &db[slash + 1..], b"'"));
                return db.to_vec();
            }
            &db[slash + 1..]
        }
    };
    if s.fs_path == b"/" {
        cat!(b"/", c)
    } else {
        cat!(s.fs_path, b"/", c)
    }
}

fn set_value(s: &Schema, log: &LogState, a: &mut AttrSet, i: u32, v: &[u8], numbers: bool) {
    use lamplighter_config::cvt;
    let u64v = || cvt::scan_u64(v).1;
    if is_status_field(i) {
        let k = i & !ATTR_INDEX_FLG_STATUS;
        // get_status_str: '' or an unknown value is "not set"
        match s.reg.smi(k).sm.status(v) {
            Some(st) => {
                if a.status.len() <= k as usize {
                    a.status.resize(k as usize + 1, None);
                }
                a.status[k as usize] = Some(st.as_bytes().to_vec());
            }
            None => unset(&mut a.mask, i),
        }
        return;
    }
    if is_sm_info_field(i) {
        let k = (i & !ATTR_INDEX_FLG_SMINFO) as usize;
        if a.sm_info.len() <= k {
            a.sm_info.resize(k + 1, None);
        }
        a.sm_info[k] = Some(v.to_vec());
        return;
    }
    match i {
        ATTR_INDEX_FULLPATH => a.fullpath = fullpath_db2attr(s, log, v),
        ATTR_INDEX_PARENT_ID => a.parent_id = pk2id(v).unwrap_or_default(),
        ATTR_INDEX_PROJID => a.projid = u64v() as u32,
        ATTR_INDEX_LINK => a.link = v.to_vec(),
        ATTR_INDEX_MD_UPDATE => a.md_update = u64v() as u32,
        ATTR_INDEX_PATH_UPDATE => a.path_update = u64v() as u32,
        ATTR_INDEX_CLASS_UPDATE => a.class_update = u64v() as u32,
        ATTR_INDEX_RM_TIME => a.rm_time = u64v() as u32,
        ATTR_INDEX_INVALID => a.invalid = cvt::scan_int(v).1 != 0,
        // separated_db2list: "+a+b+" -> "a+b"
        ATTR_INDEX_FILECLASS => a.fileclass = if v.len() >= 2 { v[1..v.len() - 1].to_vec() } else { Vec::new() },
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
    *a = AttrSet { mask: a.mask, ..AttrSet::default() };
    let gen = a.mask.std & gen_std_mask();
    add_source_fields_for_gen(&mut a.mask.std);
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
    let mut checkmain = main == 0;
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
    let stripe_bits = mask(ATTR_INDEX_STRIPE_INFO) | mask(ATTR_INDEX_STRIPE_ITEMS);
    // stripes only for files
    if a.mask.std & stripe_bits != 0 && a.has(ATTR_INDEX_TYPE) && a.type_ != b"file" {
        a.mask.std &= !stripe_bits;
    }
    if cfg!(feature = "lustre") {
        if a.mask.std & stripe_bits != 0 {
            match get_stripe_info(lmgr, &log, pk, a.has(ATTR_INDEX_STRIPE_ITEMS)) {
                Ok((info, items)) => {
                    a.stripe_info = info;
                    if let Some(items) = items {
                        a.stripe_items = items;
                    }
                    checkmain = false;
                }
                Err(DB_ATTR_MISSING | DB_NOT_EXISTS) => a.mask.std &= !stripe_bits,
                Err(rc) => return Err(rc),
            }
        }
    } else {
        // POSIX builds: no stripe attributes
        a.mask.std &= !stripe_bits;
    }
    if a.mask.std & dir_std_mask() != 0 && get_dirattrs(lmgr, &log, pk, a).is_err() {
        logs::display(&log, LVL_MAJOR, LISTMGR_TAG, format!("listmgr_get_dirattrs failed for '{pk}'").as_bytes());
        a.mask.std &= !dir_std_mask();
    }
    if checkmain {
        let q = format!("SELECT id FROM ENTRIES WHERE id='{pk}'");
        let mut res = lmgr.conn.exec(q.as_bytes(), true, false)?.expect("a result");
        if res.next_record(&log, 1)?.is_none() {
            return Err(DB_NOT_EXISTS);
        }
    }
    a.mask.std |= gen;
    generate_fields(s, &log, a);
    lmgr.nbop[crate::lmgr::OPIDX_GET] += 1;
    Ok(())
}

/// ListMgr_Exists: 1 if the entry is in ENTRIES, 0 if not, a negative
/// error code
pub fn exists(lmgr: &mut Lmgr, id: &EntryId) -> i32 {
    let q = format!("SELECT id FROM ENTRIES WHERE id='{}'", id2pk(id));
    let log = lmgr.conn.log.clone();
    loop {
        let mut res = match lmgr.conn.exec(q.as_bytes(), true, false) {
            Ok(r) => r.expect("a result"),
            Err(rc) => {
                if lmgr.delayed_retry(rc, "ListMgr_Exists", 50) {
                    continue;
                }
                return -rc;
            }
        };
        match res.next_record(&log, 1) {
            Ok(Some(_)) => return 1,
            Ok(None) => return 0,
            Err(rc) => {
                if lmgr.delayed_retry(rc, "ListMgr_Exists", 64) {
                    continue;
                }
                return -rc;
            }
        }
    }
}

/// ListMgr_EntryCount (lmgr_table_count on ENTRIES)
pub fn entry_count(lmgr: &mut Lmgr) -> Result<u64, i32> {
    let log = lmgr.conn.log.clone();
    loop {
        let r = (|| -> Result<u64, i32> {
            let mut res = lmgr.conn.exec(b"SELECT COUNT(*) FROM ENTRIES", true, false)?.expect("a result");
            let row = res.next_record(&log, 1)?.ok_or(DB_END_OF_LIST)?;
            let v = row.into_iter().next().flatten().unwrap_or_default();
            std::str::from_utf8(&v).ok().and_then(|s| s.trim().parse().ok()).ok_or(DB_REQUEST_FAILED)
        })();
        match r {
            Ok(n) => return Ok(n),
            Err(rc) if lmgr.delayed_retry(rc, "ListMgr_EntryCount", 738) => continue,
            Err(rc) => return Err(rc),
        }
    }
}

/// get_stripe_info: a file's stripe information, and its stripe items when
/// asked (Lustre builds)
pub fn get_stripe_info(lmgr: &mut Lmgr, log: &LogState, pk: &str, items: bool)
    -> Result<(StripeInfo, Option<Vec<StripeItem>>), i32> {
    let atoi = |v: &Option<Vec<u8>>| lamplighter_config::cvt::str2int_atoi(v.as_deref().unwrap_or(b""));
    let q = format!("SELECT stripe_count, stripe_size, pool_name,validator FROM {STRIPE_INFO_TABLE} WHERE id='{pk}'");
    let mut res = lmgr.conn.exec(q.as_bytes(), true, false)?.expect("a result");
    let Some(row) = res.next_record(log, 4)? else { return Err(DB_NOT_EXISTS) };
    for (i, v) in row.iter().enumerate().take(4) {
        let shown: &[u8] = v.as_deref().map(lamplighter_config::cstr).unwrap_or(b"<null>");
        logs::display(log, LVL_FULL, LISTMGR_TAG, &cat!(format!("stripe_res[{i}] = "), shown));
        if v.is_none() {
            return Err(DB_ATTR_MISSING);
        }
    }
    let pool = lamplighter_config::cstr(row[2].as_deref().unwrap_or(b""));
    let info = StripeInfo {
        stripe_count: atoi(&row[0]) as u32,
        stripe_size: atoi(&row[1]) as u32,
        pool_name: pool[..pool.len().min(16)].to_vec(),
        validator: atoi(&row[3]),
    };
    if !items {
        return Ok((info, None));
    }
    let q = format!("SELECT stripe_index,ostidx,details FROM {STRIPE_ITEMS_TABLE} WHERE id='{pk}' ORDER BY stripe_index ASC");
    let mut res = lmgr.conn.exec(q.as_bytes(), true, false)?.expect("a result");
    let n = res.num_rows();
    if !lamplighter_config::LUSTRE_HSM && info.stripe_count as u64 != n as u64 {
        logs::display(log, LVL_MAJOR, LISTMGR_TAG, format!("Warning: the number of stripe items ({n}) doesn't match stripe count ({})! (Pk='{pk}')",
            info.stripe_count).as_bytes());
    }
    let mut out = Vec::with_capacity(n as usize);
    for i in 0..n {
        let Some(row) = res.next_record(log, 4)? else { return Err(DB_END_OF_LIST) };
        let Some(idx) = row[0].as_deref() else { return Err(DB_ATTR_MISSING) };
        if i as i32 != lamplighter_config::cvt::str2int_atoi(idx) {
            logs::display(log, LVL_MAJOR, LISTMGR_TAG, &cat!(b"Warning: inconsistent stripe order: stripe ",
                lamplighter_config::cstr(idx), format!(" returned in position {i}")));
        }
        // the 20 bytes after ost_idx: ost_gen, obj_id, obj_seq
        let mut d = [0u8; 20];
        if let Some(det) = row[2].as_deref() {
            let k = det.len().min(20);
            d[..k].copy_from_slice(&det[..k]);
        }
        out.push(StripeItem {
            ost_idx: atoi(&row[1]) as u32,
            ost_gen: u32::from_le_bytes(d[0..4].try_into().expect("4 bytes")),
            obj_id: u64::from_le_bytes(d[4..12].try_into().expect("8 bytes")),
            obj_seq: u64::from_le_bytes(d[12..20].try_into().expect("8 bytes")),
        });
    }
    Ok((info, Some(out)))
}

/// listmgr_get_dirattrs: a directory's child count and average file size
pub fn get_dirattrs(lmgr: &mut Lmgr, log: &LogState, pk: &str, a: &mut AttrSet) -> Result<(), i32> {
    if a.has(ATTR_INDEX_TYPE) && a.type_ != b"dir" {
        logs::display(log, LVL_FULL, LISTMGR_TAG, &cat!(b"Type='", a.type_, b"' != 'dir' => unsetting dirattrs in attr mask"));
        a.mask.std &= !dir_std_mask();
        return Ok(());
    }
    if a.has(ATTR_INDEX_DIRCOUNT) {
        let q = format!("SELECT {} FROM {DNAMES_TABLE} WHERE parent_id='{pk}'", dirattr2str(ATTR_INDEX_DIRCOUNT));
        let mut res = lmgr.conn.exec(q.as_bytes(), true, false)?.expect("a result");
        match res.next_record(log, 1)? {
            None => a.mask.std &= !mask(ATTR_INDEX_DIRCOUNT),
            Some(row) => {
                let Some(v) = row[0].as_deref() else { return Err(DB_REQUEST_FAILED) };
                let n = lamplighter_config::cvt::str2int(lamplighter_config::cstr(v));
                if n == -1 {
                    return Err(DB_REQUEST_FAILED);
                }
                a.dircount = n as u32;
            }
        }
    }
    if a.has(ATTR_INDEX_AVGSIZE) {
        let q = format!("SELECT {} FROM {MAIN_TABLE} m, {DNAMES_TABLE} d WHERE m.id = d.id and type='file' and d.parent_id='{pk}'",
            dirattr2str(ATTR_INDEX_AVGSIZE));
        let mut res = lmgr.conn.exec(q.as_bytes(), true, false)?.expect("a result");
        match res.next_record(log, 1)? {
            None => a.mask.std &= !mask(ATTR_INDEX_AVGSIZE),
            Some(row) => match row[0].as_deref() {
                None => a.mask.std &= !mask(ATTR_INDEX_AVGSIZE),
                Some(v) => {
                    let (n, x, _) = lamplighter_config::cvt::scan_u64(lamplighter_config::cstr(v));
                    if n < 1 {
                        return Err(DB_REQUEST_FAILED);
                    }
                    a.avgsize = x;
                }
            },
        }
    }
    Ok(())
}

/// stripe_attr_set (standard attributes)
const STRIPE_BITS: u32 = mask(ATTR_INDEX_STRIPE_INFO) | mask(ATTR_INDEX_STRIPE_ITEMS);

/// gen_attr_set (standard attributes)
pub fn gen_std_mask() -> u32 {
    (0..ATTR_COUNT).filter(|&i| is_gen_field(i)).fold(0, |m, i| m | mask(i))
}

/// dir_attr_set (standard attributes)
pub fn dir_std_mask() -> u32 {
    (0..ATTR_COUNT).filter(|&i| is_dirattr(i)).fold(0, |m, i| m | mask(i))
}

/// add_source_fields_for_gen
pub fn add_source_fields_for_gen(std: &mut u32) {
    for i in 0..ATTR_COUNT {
        let fi = &FIELD_INFOS[i as usize];
        if *std & mask(i) != 0 && fi.flags & (GENERATED | DIR_ATTR) != 0 && fi.gen_index != -1 {
            *std |= mask(fi.gen_index as u32);
        }
    }
}

/// lmgr_gen_depth: '/' in the path, minus those of the root, minus 1
/// (unsigned, as in C: the root itself is 4294967295)
fn gen_depth(fs_path: &[u8], fullpath: &[u8]) -> u32 {
    let slashes = |p: &[u8]| lamplighter_config::cstr(p).iter().filter(|&&c| c == b'/').count() as u32;
    slashes(fullpath).wrapping_sub(slashes(fs_path)).wrapping_sub(1)
}

/// generate_fields (depth is the only generated attribute)
pub fn generate_fields(s: &Schema, log: &LogState, a: &mut AttrSet) {
    for i in 0..ATTR_COUNT {
        let fi = &FIELD_INFOS[i as usize];
        if a.mask.std & mask(i) == 0 || fi.flags & GENERATED == 0 {
            continue;
        }
        let src = fi.gen_index as u32;
        if a.mask.std & mask(src) == 0 {
            logs::display(log, LVL_FULL, LISTMGR_TAG, format!("Source info '{}' of generated field '{}' is not set in the database",
                FIELD_INFOS[src as usize].name, fi.name).as_bytes());
            a.mask.std &= !mask(i);
            continue;
        }
        debug_assert_eq!(i, ATTR_INDEX_DEPTH);
        a.depth = gen_depth(&s.fs_path, &a.fullpath);
        logs::display(log, LVL_FULL, LISTMGR_TAG, format!("Field '{}' auto-generated", fi.name).as_bytes());
    }
}

/// ListMgr_GenerateFields: generate the attributes of `target` that can
/// be; never leaves `a` with less than it had.
pub fn generate_target(s: &Schema, log: &LogState, a: &mut AttrSet, target: &AttrMask) -> i32 {
    let save = a.mask.std;
    let gen = gen_std_mask();
    if target.std & gen != 0 {
        a.mask.std |= target.std & gen;
        generate_fields(s, log, a);
        if target.std & !a.mask.std != 0 {
            logs::display(log, LVL_VERB, LISTMGR_TAG, format!("Field still missing (can't be generated): {:#X}",
                target.std & !a.mask.std).replace("0x", "0X").as_bytes());
            a.mask.std |= save;
            return DB_ATTR_MISSING;
        }
    }
    a.mask.std |= save;
    DB_SUCCESS
}

/// lmgr_iter_opt_t, as the read-only tools use it
#[derive(Clone, Copy, Debug, Default)]
pub struct IterOpt {
    pub list_count_max: u32,
    /// entries missing from the main tables are returned with their
    /// directory attributes only
    pub allow_no_attr: bool,
    /// cursor_id (cursor_is_set): an unsorted, limited request goes on
    /// after this entry (the policy runs' successive requests)
    pub cursor: Option<EntryId>,
}

/// A ListMgr_Iterator over the entries matching a filter.
pub struct Iter {
    res: crate::mysql::ResultSet,
    mask: AttrMask,
    allow_no_attr: bool,
    /// the request is ordered by primary key, so it can go on after the
    /// last entry returned (uses_pk_cursor, last_id)
    uses_pk_cursor: bool,
    last_id: Option<EntryId>,
    result_count: u64,
}

/// dirattr2str
fn dirattr2str(i: u32) -> &'static str {
    if i == ATTR_INDEX_DIRCOUNT { "COUNT(*)" } else { "ROUND(AVG(size),0)" }
}

/// append_dirattr_select
fn dirattr_select(out: &mut Vec<u8>, index: u32, name: &str) {
    if index == ATTR_INDEX_DIRCOUNT {
        out.extend_from_slice(format!("SELECT parent_id, {} as {name} FROM {DNAMES_TABLE} GROUP BY parent_id",
            dirattr2str(index)).as_bytes());
    } else {
        out.extend_from_slice(format!("SELECT parent_id, {} as {name} from {DNAMES_TABLE} d,{MAIN_TABLE} m WHERE d.id=m.id and m.type='file' GROUP BY parent_id",
            dirattr2str(index)).as_bytes());
    }
}

/// filter_dir_e
#[derive(Clone, Copy, PartialEq, Eq)]
enum DirFilter {
    None,
    Empty,
    Other,
}

/// dir_filter: the first condition on a directory attribute
fn dir_filter(lmgr: &Lmgr, f: &Filter, prefix: &str, numbers: bool) -> (DirFilter, Vec<u8>, u32) {
    for it in &f.items {
        if !is_dirattr(it.index) {
            continue;
        }
        let zero = matches!(it.value, filter::FValue::Int(0));
        if it.index == ATTR_INDEX_DIRCOUNT && zero && it.comp == filter::Cmp::Equal {
            logs::display(&lmgr.conn.log, LVL_FULL, LISTMGR_TAG, b"Special filter on empty directory");
            return (DirFilter::Empty, format!("{prefix}.id NOT IN (SELECT distinct(parent_id) FROM {DNAMES_TABLE})").into_bytes(),
                it.index);
        }
        let mut out = format!("dirattr{}", filter::compar2str(it.comp)).into_bytes();
        filter::print_value(&lmgr.conn, &mut out, FIELD_INFOS[it.index as usize].db_type, &it.value, numbers);
        return (DirFilter::Other, out, it.index);
    }
    (DirFilter::None, Vec::new(), 0)
}

impl Iter {
    /// ListMgr_Iterator(filter, NULL, NULL)
    pub fn new(lmgr: &mut Lmgr, s: &Schema, filter: &mut Filter, mask: AttrMask, numbers: bool) -> Result<Iter, i32> {
        Iter::new_ext(lmgr, s, Some(filter), None, None, mask, numbers)
    }

    /// ListMgr_Iterator(filter, sort, opt)
    pub fn new_ext(lmgr: &mut Lmgr, s: &Schema, filter: Option<&mut Filter>, sort: Option<(u32, Sort)>,
                   opt: Option<IterOpt>, mask: AttrMask, numbers: bool) -> Result<Iter, i32> {
        let log = lmgr.conn.log.clone();
        // check_sort
        let (mut sort_table, mut sort_dirattr, mut distinct): (Option<&str>, Option<u32>, bool) = (None, None, false);
        let sort = sort.filter(|(i, o)| *o != Sort::None && i & ATTR_INDEX_FLG_UNSPEC == 0);
        if let Some((i, _)) = sort {
            if is_main_field(i) {
                sort_table = Some(MAIN_TABLE);
            } else if is_annex_field(i) {
                sort_table = Some(ANNEX_TABLE);
            } else if i == ATTR_INDEX_STRIPE_INFO {
                sort_table = Some(STRIPE_INFO_TABLE);
            } else if i == ATTR_INDEX_STRIPE_ITEMS {
                sort_table = Some(STRIPE_ITEMS_TABLE);
                distinct = true;
            } else if is_dirattr(i) {
                sort_dirattr = Some(i);
            } else {
                logs::display(&log, LVL_CRIT, LISTMGR_TAG, format!("Invalid field for sort order (index={i})").as_bytes());
            }
        }
        let do_sort = sort_table.is_some() || sort_dirattr.is_some();
        let select_all = |req: &mut Vec<u8>, distinct: bool| {
            if !do_sort {
                logs::display(&log, LVL_FULL, LISTMGR_TAG, b"Empty filter: all records will be selected");
                *req = format!("SELECT id FROM {MAIN_TABLE}").into_bytes();
            } else if let Some(t) = sort_table {
                *req = format!("SELECT {} FROM {t}", if distinct { "DISTINCT(id)" } else { "id" }).into_bytes();
            } else if let Some(d) = sort_dirattr {
                dirattr_select(req, d, "dirattr_sort");
            }
        };
        let mut req: Vec<u8> = Vec::new();
        let mut has_where = false;
        let pk_cursor_eligible;
        match filter.filter(|f| !f.is_empty()) {
            None => {
                select_all(&mut req, distinct);
                pk_cursor_eligible = true;
            }
            Some(filter) => {
                let prefix = sort_table.unwrap_or(MAIN_TABLE);
                let (fd_type, fd_str, fd_index) = dir_filter(lmgr, filter, prefix, numbers);
                let mut where_ = Vec::new();
                let mut fcnt = FieldCount::default();
                filter::filter_where(s, &lmgr.conn, filter, &mut fcnt, &mut where_, 0, numbers);
                let nbft = [fcnt.nb_main, fcnt.nb_annex, fcnt.nb_names, fcnt.nb_stripe_info, fcnt.nb_stripe_items]
                    .iter().filter(|&&n| n > 0).count();
                if nbft == 0 && fd_type == DirFilter::None {
                    select_all(&mut req, distinct);
                    pk_cursor_eligible = true;
                } else {
                    let mut from = Vec::new();
                    let (mut query_tab, d2) = filter::filter_from(&fcnt, &mut from, None, 0);
                    distinct |= d2;
                    // only a directory attribute filter (lux-report --top-dirs
                    // --count-min): the entries table is the base (C had none,
                    // and sent `SELECT (null).id FROM  LEFT JOIN ...`; fixed)
                    if nbft == 0 {
                        from = MAIN_TABLE.as_bytes().to_vec();
                        query_tab = Some(MAIN_TABLE);
                    }
                    if nbft > 1 {
                        where_.clear();
                        let n = filter::filter2str(s, &lmgr.conn, &mut where_, filter, filter::FTable::None,
                                                   filter::AOF_PREFIX, numbers);
                        assert!(n > 0, "Inconsistent case: more than 1 filter table, but no filter???");
                    }
                    // append_dir_req
                    match sort_dirattr {
                        None => match fd_type {
                            DirFilter::None => {}
                            // (" AND " only after another condition: fixed)
                            DirFilter::Empty => {
                                let and: &[u8] = if where_.is_empty() { b"" } else { b" AND " };
                                where_.extend_from_slice(&cat!(and, fd_str));
                            }
                            DirFilter::Other => {
                                from.extend_from_slice(b" INNER JOIN (");
                                dirattr_select(&mut from, fd_index, "dirattr");
                                from.extend_from_slice(b") AS da ON id=da.parent_id");
                                let and: &[u8] = if where_.is_empty() { b"" } else { b" AND " };
                                where_.extend_from_slice(&cat!(and, fd_str));
                            }
                        },
                        Some(sd) => match fd_type {
                            DirFilter::None => {
                                from.extend_from_slice(b" INNER JOIN (");
                                dirattr_select(&mut from, sd, "dirattr_sort");
                                from.extend_from_slice(b") AS ds ON id=ds.parent_id");
                            }
                            DirFilter::Empty => {
                                from.extend_from_slice(b" INNER JOIN (");
                                dirattr_select(&mut from, sd, "dirattr_sort");
                                from.extend_from_slice(b") AS ds ON id=ds.parent_id");
                                where_.extend_from_slice(&fd_str);
                            }
                            DirFilter::Other => {
                                from.extend_from_slice(b"  LEFT JOIN (");
                                dirattr_select(&mut from, sd, "dirattr_sort");
                                from.extend_from_slice(b") ds ON id=ds.parent_id RIGHT JOIN (");
                                dirattr_select(&mut from, fd_index, "dirattr");
                                from.extend_from_slice(b") da ON id=da.parent_id");
                                where_.extend_from_slice(&fd_str);
                            }
                        },
                    }
                    let qt = query_tab.unwrap_or("(null)");
                    req = if distinct {
                        format!("SELECT DISTINCT({qt}.id) AS id").into_bytes()
                    } else {
                        format!("SELECT {qt}.id AS id").into_bytes()
                    };
                    req.extend_from_slice(b" FROM ");
                    req.extend_from_slice(&from);
                    req.extend_from_slice(b" WHERE ");
                    req.extend_from_slice(&where_);
                    has_where = true;
                    pk_cursor_eligible = nbft == 1 && query_tab == Some(MAIN_TABLE) && fd_type == DirFilter::None
                        && !distinct;
                }
            }
        }
        if let Some((i, order)) = sort.filter(|_| do_sort) {
            let o = if order == Sort::Asc { "ASC" } else { "DESC" };
            if sort_table == Some(STRIPE_INFO_TABLE) {
                req.extend_from_slice(format!(" ORDER BY {STRIPE_INFO_TABLE}.pool_name {o}").as_bytes());
            } else if sort_table == Some(STRIPE_ITEMS_TABLE) {
                req.extend_from_slice(format!(" ORDER BY {STRIPE_ITEMS_TABLE}.ostidx {o}").as_bytes());
            } else if let Some(t) = sort_table {
                req.extend_from_slice(format!(" ORDER BY {t}.{} {o}", s.field_name(i)).as_bytes());
            } else {
                req.extend_from_slice(format!(" ORDER BY dirattr_sort {o}").as_bytes());
            }
        }
        // an unsorted, limited request: split on the primary key
        let mut uses_pk_cursor = false;
        if !do_sort && pk_cursor_eligible {
            if let Some(o) = opt.filter(|o| o.list_count_max > 0) {
                uses_pk_cursor = true;
                if let Some(c) = o.cursor {
                    req.extend_from_slice(format!("{}{MAIN_TABLE}.id>'{}'", if has_where { " AND " } else { " WHERE " },
                        id2pk(&c)).as_bytes());
                }
                req.extend_from_slice(format!(" ORDER BY {MAIN_TABLE}.id ASC").as_bytes());
            }
        }
        if let Some(o) = opt.filter(|o| o.list_count_max > 0) {
            req.extend_from_slice(format!(" LIMIT {}", o.list_count_max).as_bytes());
        }
        let res = lmgr.conn.exec(&req, true, false)?.expect("a result");
        let result_count = res.num_rows();
        Ok(Iter { res, mask, allow_no_attr: opt.map_or(false, |o| o.allow_no_attr), uses_pk_cursor, last_id: None,
                  result_count })
    }

    /// An iterator over the ids a query returns (ListMgr_ListUntagged)
    pub(crate) fn from_result(res: crate::mysql::ResultSet, mask: AttrMask, opt: Option<IterOpt>) -> Iter {
        let result_count = res.num_rows();
        Iter { res, mask, allow_no_attr: opt.is_some_and(|o| o.allow_no_attr), uses_pk_cursor: false, last_id: None,
               result_count }
    }

    /// ListMgr_GetIteratorCursor: the last entry returned, to go on after
    /// it (DB_NOT_SUPPORTED: the request is not split on the primary key;
    /// DB_NOT_EXISTS: nothing returned yet)
    pub fn cursor(&self) -> Result<EntryId, i32> {
        if !self.uses_pk_cursor {
            return Err(DB_NOT_SUPPORTED);
        }
        self.last_id.ok_or(DB_NOT_EXISTS)
    }

    /// ListMgr_GetIteratorResultCount
    pub fn result_count(&self) -> u64 {
        self.result_count
    }

    /// ListMgr_GetNext: the next entry and its attributes (None at the end)
    pub fn next(&mut self, lmgr: &mut Lmgr, s: &Schema, numbers: bool) -> Result<Option<(EntryId, AttrSet)>, i32> {
        let log = lmgr.conn.log.clone();
        // each entry is read with the iterator's mask. (C reused the
        // caller's attribute set: after an entry that disappeared, the next
        // one was read with the mask the failed read left, often none, and
        // came back without its attributes. Fixed.)
        loop {
            let mut a = AttrSet { mask: self.mask, ..AttrSet::default() };
            let Some(row) = self.res.next_record(&log, 3)? else { return Ok(None) };
            let Some(pk) = row.first().cloned().flatten() else { return Err(DB_REQUEST_FAILED) };
            let Some(id) = pk2id(&pk) else {
                // parse_entry_id
                logs::display(&log, LVL_MAJOR, LISTMGR_TAG, &cat!(b"Unexpected format for database key: '", pk, b"'"));
                return Err(DB_INVALID_ARG);
            };
            self.last_id = Some(id);
            let pk = String::from_utf8_lossy(lamplighter_config::cstr(&pk)).into_owned();
            match get_by_pk(lmgr, s, &pk, &mut a, numbers) {
                Ok(()) => return Ok(Some((id, a))),
                Err(DB_NOT_EXISTS) if self.allow_no_attr => {
                    // its directory attributes only
                    a.mask = AttrMask { std: a.mask.std & dir_std_mask(), status: 0, sm_info: 0 };
                    if a.mask.std != 0 && get_dirattrs(lmgr, &log, &pk, &mut a).is_err() {
                        logs::display(&log, LVL_MAJOR, LISTMGR_TAG, format!("listmgr_get_dirattrs failed for '{pk}'").as_bytes());
                        a.mask.std &= !dir_std_mask();
                    }
                    generate_fields(s, &log, &mut a);
                    return Ok(Some((id, a)));
                }
                Err(DB_NOT_EXISTS) => continue,
                Err(rc) => return Err(rc),
            }
        }
    }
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
    add_source_fields_for_gen(&mut mask.std);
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
        if cfg!(feature = "lustre") && a.mask.std & STRIPE_BITS != 0 {
            let pk = String::from_utf8_lossy(lamplighter_config::cstr(row[0].as_deref().unwrap_or(b""))).into_owned();
            match get_stripe_info(lmgr, &log, &pk, true) {
                Ok((info, items)) => {
                    a.stripe_info = info;
                    a.stripe_items = items.unwrap_or_default();
                }
                Err(_) => a.mask.std &= !STRIPE_BITS,
            }
        }
        generate_fields(s, &log, &mut a);
        ids.push(Wagon { id, fullname: cat!(parent.fullname, b"/", a.name) });
        attrs.push(a);
    }
    Ok((ids, attrs))
}

/// rbh_scrub: walk the directory trees under `roots`, depth first, calling
/// `cb` on each set of subdirectories found. Returns the last callback
/// error (a listing error stops the walk without being returned, as in C).
pub fn scrub(lmgr: &mut Lmgr, s: &Schema, roots: &[Wagon], mask: AttrMask, numbers: bool,
             cb: &mut dyn FnMut(&mut Lmgr, &[Wagon], &[AttrSet]) -> i32) -> i32 {
    let log = lmgr.conn.log.clone();
    let mut filter = Filter::default();
    let _ = filter.add(&log, ATTR_INDEX_TYPE, filter::Cmp::Equal, filter::FValue::Str(Some(b"dir".to_vec())), 0);
    let mut stack: std::collections::VecDeque<Wagon> = roots.iter().cloned().collect();
    let mut last_err = 0;
    while let Some(dir) = stack.pop_front() {
        let (children, attrs) = match get_child(lmgr, s, &mut filter, &dir, mask, numbers) {
            Ok(x) => x,
            Err(rc) => {
                logs::display(&log, LVL_CRIT, "Scrubber", format!("ListMgr_GetChild() terminated with error {rc}").as_bytes());
                break;
            }
        };
        let rc = cb(lmgr, &children, &attrs);
        if rc != 0 {
            last_err = rc;
        }
        for c in children.into_iter().rev() {
            stack.push_front(c);
        }
    }
    last_err
}

/// A ListMgr_RmList: the entries of SOFT_RM.
pub struct RmList {
    res: crate::mysql::ResultSet,
    len: usize,
}

impl RmList {
    /// ListMgr_RmList(filter, sort): Err after the message
    pub fn new(lmgr: &mut Lmgr, s: &Schema, filter: Option<&mut Filter>, sort: Option<(u32, Sort)>, numbers: bool)
        -> Result<RmList, i32> {
        let log = lmgr.conn.log.clone();
        let mut req = b"SELECT id".to_vec();
        let nb = fieldlist(s, &mut req, &s.softrm_attr_set.clone(), Table::Softrm, "", true);
        req.extend_from_slice(format!(" FROM {SOFT_RM_TABLE}").as_bytes());
        if let Some(f) = filter {
            // lmgr_check_filter_fields
            if let Some(it) = f.items.iter().find(|it| it.flags & (filter::FILTER_FLAG_BEGIN_BLOCK | filter::FILTER_FLAG_END_BLOCK) == 0
                && !mask_test(&s.softrm_attr_set, it.index)) {
                logs::display(&log, LVL_CRIT, LISTMGR_TAG, format!("Unsupported field in filter: {} (in ListMgr_RmList())",
                    s.field_name(it.index)).as_bytes());
                return Err(DB_NOT_SUPPORTED);
            }
            req.extend_from_slice(b" WHERE ");
            if filter::filter2str(s, &lmgr.conn, &mut req, f, filter::FTable::Softrm, 0, numbers) <= 0 {
                logs::display(&log, LVL_CRIT, LISTMGR_TAG, b"Error converting filter to SQL request");
                return Err(DB_INVALID_ARG);
            }
        }
        match sort {
            None => req.extend_from_slice(b" ORDER BY rm_time ASC"),
            Some((_, Sort::None)) => {}
            Some((i, _)) if !s.is_softrm_field(i) => {
                logs::display(&log, LVL_CRIT, LISTMGR_TAG, format!("ERROR: attribute '{}' is not part of {SOFT_RM_TABLE} table",
                    s.field_name(i)).as_bytes());
                return Err(DB_INVALID_ARG);
            }
            Some((i, o)) => req.extend_from_slice(format!(" ORDER BY {} {}", s.field_name(i),
                if o == Sort::Asc { "ASC" } else { "DESC" }).as_bytes()),
        }
        let r = loop {
            let r = lmgr.conn.exec(&req, true, false);
            let rc = r.as_ref().err().copied().unwrap_or(DB_SUCCESS);
            if !lmgr.delayed_retry(rc, "ListMgr_RmList", 919) {
                break r;
            }
        };
        match r {
            Ok(Some(res)) => Ok(RmList { res, len: nb + 1 }),
            Ok(None) => Err(DB_REQUEST_FAILED),
            Err(rc) => {
                // MariaDB's message, in C's intended 1024-byte buffer (C
                // passes sizeof(1024), the size of an int: 3 characters were
                // logged; fixed)
                let e = lmgr.conn.error();
                let e = &e[..e.len().min(1023)];
                logs::display(&log, LVL_CRIT, LISTMGR_TAG, &cat!(b"DB query failed in ListMgr_RmList line 927: query=\"",
                    req, format!("\",code={rc}, "), e));
                Err(rc)
            }
        }
    }

    /// ListMgr_GetNextRmEntry
    pub fn next(&mut self, lmgr: &Lmgr, s: &Schema, numbers: bool) -> Result<Option<(EntryId, AttrSet)>, i32> {
        let log = lmgr.conn.log.clone();
        let Some(row) = self.res.next_record(&log, self.len)? else { return Ok(None) };
        let Some(pk) = row.first().cloned().flatten() else { return Err(DB_REQUEST_FAILED) };
        // the entry's key: a FID (at least one field, as C's sscanf), or in
        // a POSIX build "<fs_key>:<inode>" (C read POSIX keys with the FID
        // format, which never matches them: lux-report --deferred-rm listed
        // nothing; fixed)
        #[cfg(feature = "fid")]
        let id = EntryId::scan_sfid_partial(&pk);
        #[cfg(not(feature = "fid"))]
        let id = crate::attrset::pk2id(&pk);
        let Some(id) = id else { return Err(DB_REQUEST_FAILED) };
        let mut a = AttrSet { mask: s.softrm_attr_set, ..AttrSet::default() };
        result2attrs(s, &log, Table::Softrm, &row[1..], &mut a, numbers)?;
        Ok(Some((id, a)))
    }
}

/// ListMgr_GetRmEntry: a removed entry's attributes (those of `a`'s mask
/// that SOFT_RM has: the mask is reduced to them); DB_NOT_EXISTS when it
/// is not there
pub fn get_rm_entry(lmgr: &mut Lmgr, s: &Schema, id: &EntryId, a: &mut AttrSet, numbers: bool) -> i32 {
    let soft = s.softrm_attr_set;
    a.mask = AttrMask { std: a.mask.std & soft.std, status: a.mask.status & soft.status,
                        sm_info: a.mask.sm_info & soft.sm_info };
    let log = lmgr.conn.log.clone();
    let mut req = b"SELECT ".to_vec();
    let nb = fieldlist(s, &mut req, &a.mask.clone(), Table::Softrm, "", false);
    if nb == 0 {
        req.extend_from_slice(b"id");
    }
    req.extend_from_slice(format!(" FROM {SOFT_RM_TABLE} WHERE id='{}'", id2pk(id)).as_bytes());
    let r = loop {
        let r = lmgr.conn.exec(&req, true, false);
        let rc = r.as_ref().err().copied().unwrap_or(DB_SUCCESS);
        if !lmgr.delayed_retry(rc, "ListMgr_GetRmEntry", 1011) {
            break r;
        }
    };
    let mut res = match r {
        Ok(Some(res)) => res,
        Ok(None) => return DB_REQUEST_FAILED,
        Err(rc) => {
            let e = lmgr.conn.error();
            let e = &e[..e.len().min(1023)];
            logs::display(&log, LVL_CRIT, LISTMGR_TAG, &cat!(b"DB query failed in ListMgr_GetRmEntry line 1021: query=\"",
                req, format!("\",code={rc}, ").as_bytes(), e));
            return rc;
        }
    };
    let row = match res.next_record(&log, nb.max(1)) {
        Ok(Some(row)) => row,
        Ok(None) => return DB_NOT_EXISTS,
        Err(rc) => return rc,
    };
    if row.first().cloned().flatten().is_none() {
        return DB_REQUEST_FAILED;
    }
    match result2attrs(s, &log, Table::Softrm, &row, a, numbers) {
        Ok(()) => DB_SUCCESS,
        Err(rc) => rc,
    }
}

/// VALID_EXISTS: ListMgr_CheckStripe only checks that the stripe exists
#[cfg(feature = "lustre")]
pub const VALID_EXISTS: i32 = -2;

/// ListMgr_CheckStripe: DB_SUCCESS when the entry's stripe information is
/// in the database (VALID_EXISTS) or has this validator; DB_OUT_OF_DATE
/// when it changed; DB_NOT_EXISTS, DB_ATTR_MISSING or an error otherwise
#[cfg(feature = "lustre")]
pub fn check_stripe(lmgr: &mut Lmgr, id: &EntryId, validator: i32) -> i32 {
    let pk = id2pk(id);
    let fid = id.to_str();
    let req = format!("SELECT validator FROM {STRIPE_INFO_TABLE} WHERE id='{pk}'");
    let log = lmgr.conn.log.clone();
    let rc = loop {
        let mut res = match lmgr.conn.exec(req.as_bytes(), true, false) {
            Ok(r) => r.expect("a result"),
            Err(rc) if lmgr.delayed_retry(rc, "ListMgr_CheckStripe", 374) => continue,
            Err(rc) => break rc,
        };
        let row = match res.next_record(&log, 1) {
            Ok(r) => r,
            Err(rc) if lmgr.delayed_retry(rc, "ListMgr_CheckStripe", 380) => continue,
            Err(rc) => break rc,
        };
        let Some(row) = row else { break DB_NOT_EXISTS };
        let Some(v) = row.into_iter().next().flatten() else { break DB_ATTR_MISSING };
        let v = lamplighter_config::cstr(&v).to_vec();
        if validator == VALID_EXISTS {
            logs::display(&log, LVL_FULL, LISTMGR_TAG, &cat!(format!("{fid}: validator exists (").as_bytes(), v,
                b"): OK"));
            break DB_SUCCESS;
        } else if lamplighter_config::cvt::str2int_atoi(&v) != validator {
            logs::display(&log, LVL_FULL, LISTMGR_TAG, &cat!(format!("{fid}: stripe change detected: gen ").as_bytes(),
                v, format!("->{validator}").as_bytes()));
            break DB_OUT_OF_DATE;
        } else {
            logs::display(&log, LVL_FULL, LISTMGR_TAG, format!("{fid}: stripe gen is unchanged ({validator})").as_bytes());
            break DB_SUCCESS;
        }
    };
    logs::display(&log, LVL_FULL, LISTMGR_TAG, format!("{fid}: ListMgr_CheckStripe returns with status={rc}").as_bytes());
    rc
}

/// ListMgr_Get_FID_from_Path: the id of the entry named `name` in the
/// directory `parent`, from NAMES
pub fn get_fid_from_path(lmgr: &mut Lmgr, parent: &EntryId, name: &[u8]) -> Result<EntryId, i32> {
    let pk = id2pk(parent);
    // (C escaped the name into a 2 * RBH_NAME_MAX + 1 buffer)
    let name = &name[..name.len().min(255)];
    let escaped = lmgr.conn.escape(name);
    let req = cat!(format!("SELECT id FROM {DNAMES_TABLE} WHERE pkn=sha1(CONCAT('{pk}','/','").as_bytes(), escaped,
        b"'))");
    let log = lmgr.conn.log.clone();
    loop {
        let mut res = match lmgr.conn.exec(&req, true, false) {
            Ok(r) => r.expect("a result"),
            Err(rc) if lmgr.delayed_retry(rc, "ListMgr_Get_FID_from_Path", 488) => continue,
            Err(rc) => return Err(rc),
        };
        let row = match res.next_record(&log, 1) {
            Ok(r) => r,
            Err(rc) if lmgr.delayed_retry(rc, "ListMgr_Get_FID_from_Path", 499) => continue,
            Err(rc) => return Err(rc),
        };
        let Some(row) = row else { return Err(DB_END_OF_LIST) };
        let v = row.into_iter().next().flatten().unwrap_or_default();
        return match pk2id(&v) {
            Some(id) => Ok(id),
            None => {
                logs::display(&log, LVL_MAJOR, LISTMGR_TAG, &cat!(b"Unexpected format for database key: '",
                    lamplighter_config::cstr(&v), b"'"));
                Err(DB_INVALID_ARG)
            }
        };
    }
}
