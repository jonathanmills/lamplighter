// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/list_mgr/listmgr_reports.c
// (Copyright (C) CEA/DAM, CeCILL-C).

//! Reports (ListMgr_Report): aggregates over the entries, grouped by
//! some fields, from ACCT_STAT when every field and filter is in it,
//! else from ENTRIES (joining NAMES for parent conditions). Size
//! profiles come with lamplighter-report (stage 4).

use lamplighter_config::attrs::*;
use lamplighter_config::logs::{self, LVL_CRIT, LVL_EVENT};
use lamplighter_config::smi::DbType;

use crate::filter::{self, field_type, FTable, FieldCount, Filter, AOF_LEADING_SEP, AOF_PREFIX, AOF_SKIP_NAME};
use crate::lmgr::Lmgr;
use crate::mysql::{ResultSet, Row};
use crate::rc::*;
use crate::schema::*;
use crate::LISTMGR_TAG;

/// report_type_t
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReportType {
    Min,
    Max,
    Avg,
    Sum,
    Count,
    CountDistinct,
    GroupBy,
}

/// sort_order_t
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sort {
    None,
    Asc,
    Desc,
}

/// report_field_descr_t
#[derive(Clone, Debug)]
pub struct Field {
    /// ATTR_INDEX_FLG_COUNT for a count
    pub attr: u32,
    pub kind: ReportType,
    pub sort: Sort,
    /// a condition on the field's value (HAVING for aggregates, WHERE
    /// for grouped fields)
    pub filter: Option<(crate::filter::Cmp, crate::filter::FValue)>,
}

impl Field {
    pub fn new(attr: u32, kind: ReportType, sort: Sort) -> Field {
        Field { attr, kind, sort, filter: None }
    }
}

/// SZ_PROFIL_COUNT
pub const SZ_PROFIL_COUNT: usize = 10;

/// SZ_MIN_BY_INDEX
pub fn sz_min_by_index(i: usize) -> u64 {
    if i == 0 { 0 } else { 1u64 << ((i - 1) * 5) }
}

/// size_range[].title
pub const SZ_TITLES: [&str; SZ_PROFIL_COUNT] =
    ["0", "1~31", "32~1K-", "1K~31K", "32K~1M-", "1M~31M", "32M~1G-", "1G~31G", "32G~1T-", "+1T"];

/// profile_field_descr_t (size profiles only)
#[derive(Clone, Copy, Debug, Default)]
pub struct Profile {
    pub range_ratio_start: u32,
    pub range_ratio_len: u32,
    pub range_ratio_sort: Option<Sort>,
}

/// lmgr_iter_opt_t, as reports use it
#[derive(Clone, Copy, Debug, Default)]
pub struct ReportOpt {
    pub list_count_max: u32,
    pub force_no_acct: bool,
}

/// A report value (db_value_t): None for SQL NULL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Null,
    Text(Vec<u8>),
    Int(i64),
    Uint(u64),
}

impl Value {
    /// value_u.val_biguint as the C callers read it (NULL reads 0)
    pub fn biguint(&self) -> u64 {
        match self {
            Value::Uint(u) => *u,
            Value::Int(i) => *i as u64,
            _ => 0,
        }
    }
    pub fn text(&self) -> &[u8] {
        match self {
            Value::Text(t) => t,
            _ => b"",
        }
    }
}

/// An open report (lmgr_report_t).
pub struct Report {
    res: ResultSet,
    types: Vec<DbType>,
    /// fileclass lists: their separators are removed
    sepd: Vec<bool>,
    /// size profile and ratio columns after the fields
    profile_count: usize,
    ratio_count: usize,
}

fn field_str(s: &Schema, i: u32) -> String {
    if i == ATTR_INDEX_FLG_COUNT { "id".to_string() } else { s.field_name(i) }
}

fn sort_order(order_by: &mut String, name: &str, sort: Sort) {
    let dir = match sort {
        Sort::Asc => "ASC",
        Sort::Desc => "DESC",
        Sort::None => return,
    };
    if !order_by.is_empty() {
        order_by.push(',');
    }
    order_by.push_str(&format!("{name} {dir}"));
}

fn comma(s: &mut String) {
    if !s.is_empty() {
        s.push(',');
    }
}

/// full_acct: every field and filter is in ACCT_STAT
fn full_acct(s: &Schema, fields: &[Field], f: Option<&Filter>) -> bool {
    if fields.iter().any(|d| d.kind != ReportType::Count && d.attr != ATTR_INDEX_DIRCOUNT && !s.is_acct_field(d.attr)
        && !s.is_acct_pk(d.attr)) {
        return false;
    }
    if let Some(f) = f {
        if f.items.iter().any(|i| !s.is_acct_pk(i.index) && !s.is_acct_field(i.index)) {
            return false;
        }
    }
    true
}

fn ftype(s: &Schema, i: u32) -> DbType {
    if i == ATTR_INDEX_FLG_COUNT { DbType::Biguint } else { field_type(s, i) }
}

/// ListMgr_Report, as lux-du uses it (no profile, no limit)
pub fn report(lmgr: &mut Lmgr, s: &Schema, fields: &[Field], filter: Option<&mut Filter>, force_no_acct: bool,
              numbers: bool) -> Result<Report, i32> {
    report_ext(lmgr, s, fields, None, filter, Some(&ReportOpt { list_count_max: 0, force_no_acct }), numbers)
}

/// field_flag
fn field_flag(i: u32) -> u32 {
    if i == ATTR_INDEX_FLG_COUNT || i >= ATTR_COUNT { 0 } else { FIELD_INFOS[i as usize].flags }
}

/// append_filter_cond: "(<name> <cmp> <value>)"
fn filter_cond(lmgr: &Lmgr, out: &mut String, name: &str, f: &Field, t: DbType, numbers: bool) {
    let Some((cmp, val)) = &f.filter else { return };
    if !out.is_empty() {
        out.push_str(" AND ");
    }
    let mut v = Vec::new();
    filter::print_value(&lmgr.conn, &mut v, t, val, numbers);
    out.push_str(&format!("({name} {} {})", filter::compar2str(*cmp), String::from_utf8_lossy(&v)));
}

/// ListMgr_Report: a report over the entries (from ACCT_STAT when every
/// field and filter is in it), with an optional size profile
pub fn report_ext(lmgr: &mut Lmgr, s: &Schema, fields: &[Field], profile: Option<&Profile>, filter: Option<&mut Filter>,
                  p_opt: Option<&ReportOpt>, numbers: bool) -> Result<Report, i32> {
    let log = lmgr.conn.log.clone();
    let opt = p_opt.copied().unwrap_or_default();
    let mut filter = filter.filter(|f| !f.is_empty());
    let n = fields.len();
    let profile_len = if profile.is_some() { SZ_PROFIL_COUNT } else { 0 };
    let ratio = profile.map_or(0, |p| (p.range_ratio_len > 0) as usize);
    let mut types = vec![DbType::Text; n + profile_len];
    let mut sepd = vec![false; n];
    let (mut sel, mut group_by, mut order_by, mut having, mut where_s) =
        (String::new(), String::new(), String::new(), String::new(), String::new());
    let mut fcnt = FieldCount::default();
    let mut use_acct = false;
    let acct = full_acct(s, fields, filter.as_deref()) && !opt.force_no_acct;
    let fieldfilter = |lmgr: &Lmgr, having: &mut String, where_s: &mut String, f: &Field, a: &str, t: DbType| {
        if f.filter.is_some() {
            if f.kind != ReportType::GroupBy {
                filter_cond(lmgr, having, a, f, t, numbers);
            } else {
                filter_cond(lmgr, where_s, &field_str(s, f.attr), f, t, numbers);
            }
        }
    };
    if acct {
        // listmgr_optimizedstat: sorting by ratio first
        if let Some(p) = profile.filter(|p| p.range_ratio_len > 0) {
            sort_order(&mut order_by, "sizeratio", p.range_ratio_sort.unwrap_or(Sort::None));
        }
        for (i, d) in fields.iter().enumerate() {
            let a = format!("attr{i}");
            if d.kind == ReportType::Count || s.is_acct_pk(d.attr) || s.is_acct_field(d.attr) {
                comma(&mut sel);
                match d.kind {
                    ReportType::Min | ReportType::Max => {
                        sel.push_str(&format!("NULL as {a}"));
                        types[i] = DbType::Text;
                    }
                    ReportType::Avg => {
                        sel.push_str(&format!("ROUND(SUM({})/SUM(count)) as {a}", field_str(s, d.attr)));
                        types[i] = ftype(s, d.attr);
                    }
                    ReportType::Sum => {
                        sel.push_str(&format!("SUM({}) as {a}", field_str(s, d.attr)));
                        types[i] = ftype(s, d.attr);
                    }
                    ReportType::Count => {
                        sel.push_str(&format!("SUM(count) as {a}"));
                        types[i] = DbType::Biguint;
                    }
                    ReportType::CountDistinct => {
                        sel.push_str(&format!("COUNT(DISTINCT({})) as {a}", field_str(s, d.attr)));
                        types[i] = DbType::Biguint;
                    }
                    ReportType::GroupBy => {
                        sel.push_str(&format!("{} as {a}", field_str(s, d.attr)));
                        comma(&mut group_by);
                        group_by.push_str(&a);
                        types[i] = ftype(s, d.attr);
                    }
                }
                sort_order(&mut order_by, &a, d.sort);
            } else {
                comma(&mut sel);
                sel.push_str(&format!("NULL as {a}"));
                types[i] = DbType::Text;
            }
            fieldfilter(lmgr, &mut having, &mut where_s, d, &a, types[i]);
            sepd[i] = field_flag(d.attr) & SEPD_LIST != 0;
        }
        if profile.is_some() {
            for (k, sz) in SZ_FIELDS.iter().enumerate() {
                comma(&mut sel);
                sel.push_str(&format!("SUM({sz})"));
                types[n + k] = DbType::Biguint;
            }
            if let Some(p) = profile.filter(|p| p.range_ratio_len > 0) {
                comma(&mut sel);
                let st = p.range_ratio_start as usize;
                sel.push_str(&format!("SUM({}", SZ_FIELDS[st]));
                for k in 1..p.range_ratio_len as usize {
                    sel.push_str(&format!("+{}", SZ_FIELDS[st + k]));
                }
                sel.push_str(")/SUM(count) as sizeratio");
            }
        }
        use_acct = true;
    } else {
        if let Some(p) = profile.filter(|p| p.range_ratio_len > 0) {
            comma(&mut order_by);
            order_by.push_str(if p.range_ratio_sort == Some(Sort::Asc) { "sizeratio ASC" } else { "sizeratio DESC" });
        }
        for (i, d) in fields.iter().enumerate() {
            if d.kind != ReportType::Count && d.kind != ReportType::CountDistinct {
                if is_main_field(d.attr) {
                    fcnt.nb_main += 1;
                } else if is_annex_field(d.attr) {
                    fcnt.nb_annex += 1;
                } else {
                    logs::display(&log, LVL_CRIT, LISTMGR_TAG, format!("Error: report on attribute '{}' (index={}) is not supported (report item #{i}).",
                        s.field_name(d.attr), d.attr).as_bytes());
                    return Err(DB_NOT_SUPPORTED);
                }
            }
            let a = format!("attr{i}");
            comma(&mut sel);
            let fs = field_str(s, d.attr);
            match d.kind {
                ReportType::Min => sel.push_str(&format!("MIN({fs}) as {a}")),
                ReportType::Max => sel.push_str(&format!("MAX({fs}) as {a}")),
                ReportType::Avg => sel.push_str(&format!("ROUND(AVG({fs})) as {a}")),
                ReportType::Sum => sel.push_str(&format!("SUM({fs}) as {a}")),
                ReportType::Count => sel.push_str(&format!("COUNT(*) as {a}")),
                ReportType::CountDistinct => sel.push_str(&format!("COUNT(DISTINCT({fs})) as {a}")),
                ReportType::GroupBy => {
                    sel.push_str(&format!("{fs} as {a}"));
                    comma(&mut group_by);
                    group_by.push_str(&a);
                }
            }
            types[i] = match d.kind {
                ReportType::Count | ReportType::CountDistinct => DbType::Biguint,
                _ => ftype(s, d.attr),
            };
            sort_order(&mut order_by, &a, d.sort);
            fieldfilter(lmgr, &mut having, &mut where_s, d, &a, types[i]);
            sepd[i] = field_flag(d.attr) & SEPD_LIST != 0;
        }
        if let Some(p) = profile {
            comma(&mut sel);
            sel.push_str("SUM(size=0)");
            for k in 1..SZ_PROFIL_COUNT - 1 {
                sel.push_str(&format!(",SUM({SZRANGE_FUNC}(size)={})", k - 1));
            }
            sel.push_str(&format!(",SUM({SZRANGE_FUNC}(size)>={})", SZ_PROFIL_COUNT - 1));
            for k in 0..SZ_PROFIL_COUNT {
                types[n + k] = DbType::Biguint;
            }
            if p.range_ratio_len > 0 {
                comma(&mut sel);
                let st = p.range_ratio_start as usize;
                sel.push_str(&format!("SUM(size>={}", sz_min_by_index(st)));
                if st + p.range_ratio_len as usize >= SZ_PROFIL_COUNT {
                    sel.push(')');
                } else {
                    sel.push_str(&format!(" and size<{})", sz_min_by_index(st + p.range_ratio_len as usize)));
                }
                sel.push_str("/COUNT(*) as sizeratio");
            }
        }
    }
    let mut where_ = where_s.into_bytes();
    let mut filter_name: Option<Vec<u8>> = None;
    if let Some(f) = filter.as_deref_mut() {
        if acct {
            let lead = if where_.is_empty() { 0 } else { AOF_LEADING_SEP };
            let nf = filter::filter2str(s, &lmgr.conn, &mut where_, f, FTable::Acct, lead | AOF_PREFIX, numbers);
            if nf > 0 {
                use_acct = true;
            }
        } else {
            let lead = if where_.is_empty() { 0 } else { AOF_LEADING_SEP };
            filter::filter_where(s, &lmgr.conn, f, &mut fcnt, &mut where_, lead | AOF_SKIP_NAME, numbers);
            let mut fname = Vec::new();
            fcnt.nb_names = filter::filter2str(s, &lmgr.conn, &mut fname, f, FTable::Dnames, 0, numbers);
            filter_name = Some(fname);
        }
    }
    let mut req = format!("SELECT {sel} FROM ").into_bytes();
    if use_acct {
        req.extend_from_slice(ACCT_TABLE.as_bytes());
    } else {
        let (first, _) = filter::filter_from(&fcnt, &mut req, None, AOF_SKIP_NAME);
        if let Some(fname) = filter_name.filter(|f| !f.is_empty()) {
            req.extend_from_slice(b" INNER JOIN (SELECT DISTINCT(id) FROM NAMES WHERE ");
            req.extend_from_slice(&fname);
            req.extend_from_slice(format!(") N ON {}.id=N.id", first.unwrap_or("(null)")).as_bytes());
        }
    }
    if !where_.is_empty() {
        req.extend_from_slice(b" WHERE ");
        req.extend_from_slice(&where_);
    }
    if !group_by.is_empty() {
        req.extend_from_slice(format!(" GROUP BY {group_by}").as_bytes());
    }
    if !having.is_empty() {
        req.extend_from_slice(format!(" HAVING {having}").as_bytes());
    }
    if !order_by.is_empty() {
        req.extend_from_slice(format!(" ORDER BY {order_by}").as_bytes());
    }
    if opt.list_count_max > 0 {
        req.extend_from_slice(format!(" LIMIT {}", opt.list_count_max).as_bytes());
    }
    let r = loop {
        let r = lmgr.conn.exec(&req, true, use_acct);
        let rc = r.as_ref().err().copied().unwrap_or(DB_SUCCESS);
        if !lmgr.delayed_retry(rc, "ListMgr_Report", 587) {
            break r;
        }
    };
    match r {
        Ok(Some(res)) => Ok(Report { res, types, sepd, profile_count: profile_len, ratio_count: ratio }),
        Ok(None) => Err(DB_NOT_EXISTS),
        Err(DB_NOT_EXISTS) if use_acct => {
            let new_opt = ReportOpt { list_count_max: p_opt.map_or(0, |o| o.list_count_max), force_no_acct: true };
            logs::display(&log, LVL_EVENT, LISTMGR_TAG, b"No accounting info: switching to standard query mode");
            report_ext(lmgr, s, fields, profile, filter, Some(&new_opt), numbers)
        }
        Err(rc) => Err(rc),
    }
}

/// parsedbtype: None when the value cannot be parsed
fn parse(v: &[u8], t: DbType, numbers: bool) -> Option<Value> {
    use lamplighter_config::cvt;
    Some(match t {
        DbType::Text | DbType::EnumFtype | DbType::Id => Value::Text(v.to_vec()),
        DbType::UidGid if !numbers => Value::Text(v.to_vec()),
        DbType::Biguint => {
            let (n, x, _) = cvt::scan_u64(v);
            if n < 1 {
                return None;
            }
            Value::Uint(x)
        }
        _ => {
            let (n, x, _) = cvt::scan_int(v);
            if n < 1 {
                return None;
            }
            Value::Int(x as i64)
        }
    })
}

impl Report {
    /// ListMgr_GetNextReportItem: the next row, None at the end.
    pub fn next(&mut self, lmgr: &Lmgr, numbers: bool) -> Result<Option<Vec<Value>>, i32> {
        Ok(self.next_with_profile(lmgr, numbers)?.map(|(v, _)| v))
    }

    /// ListMgr_GetNextReportItem with the size profile
    pub fn next_with_profile(&mut self, lmgr: &Lmgr, numbers: bool)
        -> Result<Option<(Vec<Value>, [u64; SZ_PROFIL_COUNT])>, i32> {
        let log = lmgr.conn.log.clone();
        let nf = self.types.len() - self.profile_count;
        let total = nf + self.profile_count + self.ratio_count;
        let Some(row): Option<Row> = self.res.next_record(&log, total)? else { return Ok(None) };
        let mut out = Vec::new();
        for (i, f) in row.iter().enumerate().take(nf) {
            match f {
                None => out.push(Value::Null),
                Some(v) => match parse(lamplighter_config::cstr(v), self.types[i], numbers) {
                    Some(Value::Text(t)) if self.sepd[i] => {
                        // separated_db2list_inplace
                        out.push(Value::Text(if t.len() >= 2 { t[1..t.len() - 1].to_vec() } else { Vec::new() }));
                    }
                    Some(x) => out.push(x),
                    None => {
                        logs::display(&log, LVL_CRIT, LISTMGR_TAG, &lamplighter_config::cat!(
                            format!("Could not parse result field #{i}: value='"), v, b"'"));
                        return Err(DB_INVALID_ARG);
                    }
                },
            }
        }
        let mut prof = [0u64; SZ_PROFIL_COUNT];
        for (k, p) in prof.iter_mut().enumerate().take(self.profile_count) {
            let idx = nf + k;
            if let Some(Some(v)) = row.get(idx) {
                match parse(lamplighter_config::cstr(v), DbType::Biguint, numbers) {
                    Some(x) => *p = x.biguint(),
                    None => {
                        logs::display(&log, LVL_CRIT, LISTMGR_TAG, &lamplighter_config::cat!(
                            format!("Could not parse result field #{idx}: value='"), v, b"'"));
                        return Err(DB_INVALID_ARG);
                    }
                }
            }
        }
        Ok(Some((out, prof)))
    }
}
