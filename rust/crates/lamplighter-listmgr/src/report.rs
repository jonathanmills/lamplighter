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

/// report_field_descr_t (without report filters)
#[derive(Clone, Copy, Debug)]
pub struct Field {
    /// ATTR_INDEX_FLG_COUNT for a count
    pub attr: u32,
    pub kind: ReportType,
    pub sort: Sort,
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

/// ListMgr_Report
pub fn report(lmgr: &mut Lmgr, s: &Schema, fields: &[Field], filter: Option<&mut Filter>, force_no_acct: bool,
              numbers: bool) -> Result<Report, i32> {
    let log = lmgr.conn.log.clone();
    let mut filter = filter.filter(|f| !f.is_empty());
    let mut types = vec![DbType::Text; fields.len()];
    let (mut sel, mut group_by, mut order_by) = (String::new(), String::new(), String::new());
    let mut where_: Vec<u8> = Vec::new();
    let mut fcnt = FieldCount::default();
    let mut use_acct = false;
    let acct = full_acct(s, fields, filter.as_deref()) && !force_no_acct;
    for (i, d) in fields.iter().enumerate() {
        let a = format!("attr{i}");
        if acct {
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
            continue;
        }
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
    }
    if acct {
        use_acct = true;
    }
    let mut filter_name: Option<Vec<u8>> = None;
    if let Some(f) = filter.as_deref_mut() {
        if acct {
            let lead = if where_.is_empty() { 0 } else { AOF_LEADING_SEP };
            let n = filter::filter2str(s, &lmgr.conn, &mut where_, f, FTable::Acct, lead | AOF_PREFIX, numbers);
            if n > 0 {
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
    if !order_by.is_empty() {
        req.extend_from_slice(format!(" ORDER BY {order_by}").as_bytes());
    }
    let r = loop {
        let r = lmgr.conn.exec(&req, true, use_acct);
        let rc = r.as_ref().err().copied().unwrap_or(DB_SUCCESS);
        if !lmgr.delayed_retry(rc, "ListMgr_Report", 587) {
            break r;
        }
    };
    match r {
        Ok(Some(res)) => Ok(Report { res, types }),
        Ok(None) => Err(DB_NOT_EXISTS),
        Err(DB_NOT_EXISTS) if use_acct => {
            logs::display(&log, LVL_EVENT, LISTMGR_TAG, b"No accounting info: switching to standard query mode");
            report(lmgr, s, fields, filter, true, numbers)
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
        let log = lmgr.conn.log.clone();
        let Some(row): Option<Row> = self.res.next_record(&log, self.types.len())? else { return Ok(None) };
        let mut out = Vec::new();
        for (i, f) in row.iter().enumerate() {
            match f {
                None => out.push(Value::Null),
                Some(v) => match parse(lamplighter_config::cstr(v), self.types[i], numbers) {
                    Some(x) => out.push(x),
                    None => {
                        logs::display(&log, LVL_CRIT, LISTMGR_TAG, &lamplighter_config::cat!(
                            format!("Could not parse result field #{i}: value='"), v, b"'"));
                        return Err(DB_INVALID_ARG);
                    }
                },
            }
        }
        Ok(Some(out))
    }
}
