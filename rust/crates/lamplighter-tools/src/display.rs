// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/robinhood/cmd_helpers.c and .h (the
// report display helpers: attr[], attr_info, attrindex2name,
// attrindex2len, print_attr_list_custom, display_report, print_brief_sz)
// (Copyright (C) CEA/DAM, CeCILL-C).

//! How the reports print: column titles and widths per attribute, report
//! rows (one value per column, some left out when NULL), size profiles.

use lamplighter_config::attrs::*;
use lamplighter_config::cat;
use lamplighter_config::cvt::{fmt_f64, format_file_size};
use lamplighter_config::smi::{CritType, Registry};
use lamplighter_listmgr::attrset::AttrSet;
use lamplighter_listmgr::fsinfo::EntryId;
use lamplighter_listmgr::report::{sz_min_by_index, Field, Profile, ReportType, Value, SZ_PROFIL_COUNT, SZ_TITLES};

use crate::{class_format, mode_string, pad, status_format, Out};

/// strftime("%Y/%m/%d %T") of a time, local
pub fn date_str(t: u32) -> Vec<u8> {
    date_str_signed(t as i64)
}

/// date_str of a signed time_t (before 1970 too)
pub fn date_str_signed(t: i64) -> Vec<u8> {
    let tt = t as libc::time_t;
    let mut buf = [0u8; 128];
    // SAFETY: localtime_r into a local struct; strftime bounded by buf.
    let n = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&tt, &mut tm);
        libc::strftime(buf.as_mut_ptr() as *mut libc::c_char, buf.len(), b"%Y/%m/%d %T\0".as_ptr() as *const libc::c_char,
                       &tm)
    };
    buf[..n].to_vec()
}

/// What print_attr_values does for an entry without a path
/// (name_resolver): None for "n/a".
pub type NameResolver<'a> = &'a mut dyn FnMut(&EntryId, &mut AttrSet) -> Vec<u8>;

/// DEV_BSIZE
pub const DEV_BSIZE: u64 = 512;
/// ATTR_INDEX_COUNT, ATTR_INDEX_ID (display-only indexes)
pub const ATTR_INDEX_COUNT: u32 = ATTR_INDEX_FLG_COUNT;
pub const ATTR_INDEX_ID: u32 = ATTR_INDEX_FLG_UNSPEC | 0x1;

const PROF_CNT_LEN: usize = 8;
const PROF_RATIO_LEN: usize = 7;

/// result2str_func
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Printer {
    Status,
    SmInfo,
    Class,
    Count,
    Int,
    Str,
    Size,
    Space,
    Empty,
    /// no result printer in C (never used for report results)
    None,
}

/// struct attr_display_spec
#[derive(Clone, Debug)]
pub struct Spec {
    pub index: u32,
    pub name: Vec<u8>,
    pub len_csv: usize,
    pub len_full: usize,
    pub printer: Printer,
}

const STRIPE_TITLE: &str = "stripe_cnt, stripe_size,      pool";

fn table() -> Vec<(u32, &'static str, usize, usize, Printer)> {
    use Printer::*;
    let st = STRIPE_TITLE.len() + 1; // sizeof()
    vec![
        (ATTR_INDEX_FULLPATH, "path", 40, 40, None),
        (ATTR_INDEX_NAME, "name", 10, 10, None),
        (ATTR_INDEX_DEPTH, "depth", 3, 3, None),
        (ATTR_INDEX_DIRCOUNT, "dircount", 8, 8, None),
        (ATTR_INDEX_TYPE, "type", 8, 8, Str),
        (ATTR_INDEX_MODE, "mode", 4, 6, None),
        (ATTR_INDEX_NLINK, "nlink", 5, 5, None),
        (ATTR_INDEX_PARENT_ID, "parent_id", 20, 20, None),
        (ATTR_INDEX_UID, "user", 10, 10, Str),
        (ATTR_INDEX_GID, "group", 10, 10, Str),
        (ATTR_INDEX_PROJID, "projid", 10, 10, Int),
        (ATTR_INDEX_LINK, "link", 20, 20, None),
        (ATTR_INDEX_FILECLASS, "fileclass", 30, 30, Class),
        (ATTR_INDEX_LAST_ACCESS, "last_access", 20, 20, None),
        (ATTR_INDEX_LAST_MOD, "last_mod", 20, 20, None),
        (ATTR_INDEX_LAST_MDCHANGE, "last_mdchange", 20, 20, None),
        (ATTR_INDEX_CREATION_TIME, "creation", 20, 20, None),
        (ATTR_INDEX_RM_TIME, "rm_time", 20, 20, None),
        (ATTR_INDEX_MD_UPDATE, "md updt", 20, 20, None),
        (ATTR_INDEX_PATH_UPDATE, "path updt", 20, 20, None),
        (ATTR_INDEX_CLASS_UPDATE, "class updt", 20, 20, None),
        (ATTR_INDEX_BLOCKS, "spc_used", 15, 10, Space),
        (ATTR_INDEX_AVGSIZE, "avgsize", 15, 10, None),
        (ATTR_INDEX_SIZE, "size", 15, 10, Size),
        (ATTR_INDEX_INVALID, "invalid", 3, 3, None),
        (ATTR_INDEX_STRIPE_INFO, STRIPE_TITLE, st, st, None),
        (ATTR_INDEX_STRIPE_ITEMS, "stripes", 30, 30, None),
        (ATTR_INDEX_COUNT, "count", 10, 10, Count),
        (ATTR_INDEX_ID, "id", 25, 25, None),
    ]
}

/// The display context: the registry (status and attribute names) and
/// uid_gid_as_numbers (users and groups print as numbers).
pub struct Display<'a> {
    pub reg: &'a Registry,
    pub numbers: bool,
}

impl Display<'_> {
    /// attr_info
    pub fn spec(&self, index: u32) -> Spec {
        if index & ATTR_INDEX_FLG_MASK == ATTR_INDEX_FLG_STATUS {
            let smi = self.reg.smi(index & !ATTR_INDEX_FLG_STATUS);
            return Spec { index, name: smi.user_name.clone(), len_csv: 15, len_full: 15, printer: Printer::Status };
        }
        if index & ATTR_INDEX_FLG_MASK == ATTR_INDEX_FLG_SMINFO {
            let a = &self.reg.attrs[(index & !ATTR_INDEX_FLG_SMINFO) as usize];
            return Spec { index, name: a.user_attr_name.clone(), len_csv: 15, len_full: 15, printer: Printer::SmInfo };
        }
        for (i, name, lc, lf, p) in table() {
            if i == index {
                let p = if self.numbers && (i == ATTR_INDEX_UID || i == ATTR_INDEX_GID) { Printer::Int } else { p };
                return Spec { index, name: name.as_bytes().to_vec(), len_csv: lc, len_full: lf, printer: p };
            }
        }
        Spec { index, name: b"?".to_vec(), len_csv: 1, len_full: 1, printer: Printer::Empty }
    }

    /// attrindex2name
    pub fn name(&self, index: u32) -> Vec<u8> {
        let s = self.spec(index);
        if s.printer == Printer::Empty { b"?".to_vec() } else { s.name }
    }

    /// attrindex2len
    pub fn len(&self, index: u32, csv: bool) -> usize {
        if index & ATTR_INDEX_FLG_MASK == ATTR_INDEX_FLG_STATUS {
            return 15;
        }
        if index & ATTR_INDEX_FLG_MASK == ATTR_INDEX_FLG_SMINFO {
            return 30;
        }
        let s = self.spec(index);
        if s.printer == Printer::Empty { 1 } else if csv { s.len_csv } else { s.len_full }
    }

    /// The value of a report column (rec->result2str)
    fn result2str(&self, p: Printer, v: &Value, csv: bool) -> Vec<u8> {
        let text = || -> Option<&[u8]> {
            match v {
                Value::Text(t) => Some(t),
                _ => None,
            }
        };
        let int = || match v {
            Value::Int(i) => *i as i32,
            Value::Uint(u) => *u as i32,
            _ => 0,
        };
        match p {
            Printer::Status => status_format(text()).to_vec(),
            Printer::Class => class_format(text()).to_vec(),
            Printer::Count => v.biguint().to_string().into_bytes(),
            Printer::Int => int().to_string().into_bytes(),
            Printer::Str => text().map(|t| t.to_vec()).unwrap_or_else(|| b"(null)".to_vec()),
            Printer::Size => if csv { v.biguint().to_string().into_bytes() } else { format_file_size(v.biguint()) },
            Printer::Space => {
                let b = v.biguint().wrapping_mul(DEV_BSIZE);
                if csv { b.to_string().into_bytes() } else { format_file_size(b) }
            }
            Printer::SmInfo => match v {
                Value::Text(t) => t.clone(),
                Value::Int(i) => i.to_string().into_bytes(),
                Value::Uint(u) => u.to_string().into_bytes(),
                Value::Null => b"(null)".to_vec(),
            },
            Printer::Empty | Printer::None => Vec::new(),
        }
    }

    /// attrdesc2name
    fn desc_name(&self, d: &Field, spec: &Spec) -> Vec<u8> {
        match d.attr {
            ATTR_INDEX_COUNT if d.kind == ReportType::Count => b"count".to_vec(),
            ATTR_INDEX_SIZE => match d.kind {
                ReportType::Min => b"min_size".to_vec(),
                ReportType::Max => b"max_size".to_vec(),
                ReportType::Avg => b"avg_size".to_vec(),
                ReportType::Sum => b"volume".to_vec(),
                _ => b"size".to_vec(),
            },
            _ => spec.name.clone(),
        }
    }

    /// display_report: the header (when asked) and one row (when given)
    #[allow(clippy::too_many_arguments)]
    pub fn report_row(&self, out: &mut Out, descr: &[Field], result: Option<&[Value]>, prof_descr: Option<&Profile>,
                      prof: Option<&[u64; SZ_PROFIL_COUNT]>, csv: bool, header: bool, rank: i32) {
        let count = result.map_or(descr.len(), |r| descr.len().min(r.len()));
        let len = |s: &Spec| if csv { s.len_csv } else { s.len_full };
        if header {
            if rank != 0 {
                out.write(b"rank, ");
            }
            let s0 = self.spec(descr[0].attr);
            out.write(&pad(&self.desc_name(&descr[0], &s0), len(&s0), false));
            for (i, d) in descr.iter().enumerate().take(count).skip(1) {
                if result.map_or(true, |r| r[i] != Value::Null) {
                    let s = self.spec(d.attr);
                    out.write(&cat!(b", ", pad(&self.desc_name(d, &s), len(&s), false)));
                }
            }
            if let Some(p) = prof_descr {
                for t in SZ_TITLES {
                    out.write(&cat!(b", ", pad(t.as_bytes(), PROF_CNT_LEN, false)));
                }
                if p.range_ratio_len > 0 {
                    let st = p.range_ratio_start as usize;
                    let t = if st + p.range_ratio_len as usize == SZ_PROFIL_COUNT {
                        format!("ratio({}..inf)", brief_sz(sz_min_by_index(st)))
                    } else {
                        format!("ratio({}..{})", brief_sz(sz_min_by_index(st)),
                            brief_sz(sz_min_by_index(st + p.range_ratio_len as usize) - 1))
                    };
                    out.write(&cat!(b", ", pad(t.as_bytes(), PROF_RATIO_LEN, false)));
                }
            }
            out.write(b"\n");
        }
        let Some(result) = result else { return };
        if rank != 0 {
            out.write(format!("{rank:4}, ").as_bytes());
        }
        for (i, d) in descr.iter().enumerate().take(count) {
            let s = self.spec(d.attr);
            if result[i] != Value::Null || i == 0 {
                out.write(&cat!(if i == 0 { &b""[..] } else { b", " },
                    pad(&self.result2str(s.printer, &result[i], csv), len(&s), false)));
            }
        }
        if let (Some(p), Some(prof)) = (prof_descr, prof) {
            let (mut tot, mut range) = (0u64, 0u64);
            for (i, c) in prof.iter().enumerate() {
                out.write(&cat!(b", ", pad(c.to_string().as_bytes(), PROF_CNT_LEN, false)));
                tot = tot.wrapping_add(*c);
                let st = p.range_ratio_start as usize;
                if p.range_ratio_len > 0 && i >= st && i < st + p.range_ratio_len as usize {
                    range = range.wrapping_add(*c);
                }
            }
            if p.range_ratio_len > 0 {
                out.write(&cat!(b", ", fmt_f64(b"%.2f%%\0", 100.0 * range as f64 / tot as f64)));
            }
        }
        out.write(b"\n");
    }
}

impl Display<'_> {
    /// print_sm_attr: a status manager attribute (its database text)
    fn sm_attr(&self, index: u32, raw: &[u8], csv: bool) -> Vec<u8> {
        use lamplighter_config::cvt::{scan_int, scan_u64};
        let def = self.reg.attrs[index as usize].def;
        let raw = lamplighter_config::cstr(raw);
        match def.crit_type {
            CritType::String => raw.to_vec(),
            CritType::Bool => if scan_int(raw).1 != 0 { b"yes".to_vec() } else { b"no".to_vec() },
            CritType::Duration => {
                let t = scan_u64(raw).1 as u32;
                if t == 0 { b"0".to_vec() } else { date_str(t) }
            }
            CritType::Size => {
                let v = scan_u64(raw).1;
                if csv { v.to_string().into_bytes() } else { format_file_size(v) }
            }
            CritType::Int => scan_int(raw).1.to_string().into_bytes(),
            CritType::Int64 => String::from_utf8_lossy(raw).trim().parse::<i64>().unwrap_or(0).to_string().into_bytes(),
            CritType::Float => fmt_f64(b"%.2f\0", String::from_utf8_lossy(raw).trim().parse::<f64>().unwrap_or(0.0)),
            CritType::Type => b"unknown/unhandled type".to_vec(),
        }
    }

    /// attr2str: an attribute of an entry, as reports print it
    pub fn attr2str(&self, a: &mut AttrSet, id: &EntryId, index: u32, csv: bool,
                    resolver: Option<NameResolver>) -> Vec<u8> {
        if index != ATTR_INDEX_FULLPATH && index != ATTR_INDEX_ID && !a.has(index) {
            return Vec::new();
        }
        if index & ATTR_INDEX_FLG_MASK == ATTR_INDEX_FLG_STATUS {
            return a.status_of(index & !ATTR_INDEX_FLG_STATUS).unwrap_or(b"").to_vec();
        }
        if index & ATTR_INDEX_FLG_MASK == ATTR_INDEX_FLG_SMINFO {
            let k = index & !ATTR_INDEX_FLG_SMINFO;
            let raw = a.sm_info_of(k).unwrap_or(b"").to_vec();
            return self.sm_attr(k, &raw, csv);
        }
        let size = |v: u64| if csv { v.to_string().into_bytes() } else { format_file_size(v) };
        match index {
            ATTR_INDEX_ID => id.to_str().into_bytes(),
            ATTR_INDEX_FULLPATH => {
                if a.has(ATTR_INDEX_FULLPATH) {
                    a.fullpath.clone()
                } else if let Some(r) = resolver {
                    r(id, a)
                } else {
                    b"n/a".to_vec()
                }
            }
            ATTR_INDEX_AVGSIZE => size(a.avgsize),
            ATTR_INDEX_DIRCOUNT => a.dircount.to_string().into_bytes(),
            ATTR_INDEX_PARENT_ID => a.parent_id.to_str().into_bytes(),
            ATTR_INDEX_LINK => a.link.clone(),
            ATTR_INDEX_TYPE => a.type_.clone(),
            ATTR_INDEX_NLINK => (a.nlink as u32).to_string().into_bytes(),
            ATTR_INDEX_DEPTH => a.depth.to_string().into_bytes(),
            ATTR_INDEX_NAME => a.name.clone(),
            ATTR_INDEX_MODE => {
                if csv {
                    // "%#03o"
                    let o = if a.mode == 0 { "0".to_string() } else { format!("0{:o}", a.mode) };
                    format!("{o:0>3}").into_bytes()
                } else {
                    mode_string(a.mode).to_vec()
                }
            }
            ATTR_INDEX_UID | ATTR_INDEX_GID => {
                let o = if index == ATTR_INDEX_UID { &a.uid } else { &a.gid };
                if self.numbers { o.num.to_string().into_bytes() } else { o.txt.clone() }
            }
            ATTR_INDEX_BLOCKS => size(a.blocks.wrapping_mul(DEV_BSIZE)),
            ATTR_INDEX_SIZE => size(a.size),
            ATTR_INDEX_LAST_ACCESS => date_str(a.last_access as u32),
            ATTR_INDEX_LAST_MOD => date_str(a.last_mod as u32),
            ATTR_INDEX_LAST_MDCHANGE => date_str(a.last_mdchange as u32),
            ATTR_INDEX_CREATION_TIME => date_str(a.creation_time as u32),
            ATTR_INDEX_RM_TIME => date_str(a.rm_time),
            ATTR_INDEX_MD_UPDATE => date_str(a.md_update),
            ATTR_INDEX_PATH_UPDATE => date_str(a.path_update),
            ATTR_INDEX_FILECLASS => a.fileclass.clone(),
            ATTR_INDEX_CLASS_UPDATE => date_str(a.class_update),
            ATTR_INDEX_INVALID => if a.invalid { b"yes".to_vec() } else { b"no".to_vec() },
            ATTR_INDEX_STRIPE_INFO if lamplighter_listmgr::LUSTRE => {
                let si = &a.stripe_info;
                let sz: Vec<u8> = if csv { si.stripe_size.to_string().into_bytes() } else { format_file_size(si.stripe_size as u64) };
                cat!(pad(si.stripe_count.to_string().as_bytes(), 10, false), b", ", pad(&sz, 11, false), b", ",
                    pad(&si.pool_name, 9, false))
            }
            ATTR_INDEX_STRIPE_ITEMS if lamplighter_listmgr::LUSTRE => {
                if a.stripe_items.is_empty() {
                    return b"(none)".to_vec();
                }
                let f = |s: &lamplighter_listmgr::attrset::StripeItem| if csv {
                    format!("ost#{}:{}", s.ost_idx, s.obj_id as u32)
                } else {
                    format!("ost#{}: {}", s.ost_idx, s.obj_id as u32)
                };
                a.stripe_items.iter().map(f).collect::<Vec<_>>().join(", ").into_bytes()
            }
            _ => b"?".to_vec(),
        }
    }

    /// print_attr_list_custom: the titles of a list of attributes
    pub fn print_attr_list(&self, out: &mut Out, rank: bool, list: &[u32], csv: bool, custom: Option<&[u8]>) {
        let mut line = Vec::new();
        let mut comma = false;
        if rank {
            line.extend_from_slice(b"rank");
            comma = true;
        }
        for &i in list {
            let sp = self.spec(i);
            if comma {
                line.extend_from_slice(b", ");
            }
            line.extend_from_slice(&pad(&sp.name, if csv { sp.len_csv } else { sp.len_full }, false));
            comma = true;
        }
        if let Some(c) = custom {
            if comma {
                line.extend_from_slice(b", ");
            }
            line.extend_from_slice(&pad(c, c.len(), false));
        }
        line.push(b'\n');
        out.write(&line);
    }

    /// print_attr_values_custom: one entry's attributes
    #[allow(clippy::too_many_arguments)]
    pub fn print_attr_values(&self, out: &mut Out, rank: i32, list: &[u32], a: &mut AttrSet, id: &EntryId, csv: bool,
                             mut resolver: Option<NameResolver>, custom: Option<&[u8]>) {
        let mut line = Vec::new();
        let mut comma = false;
        if rank != 0 {
            line.extend_from_slice(format!("{rank:4}").as_bytes());
            comma = true;
        }
        for &i in list {
            let sp = self.spec(i);
            let v = self.attr2str(a, id, i, csv, resolver.as_mut().map(|r| &mut **r as NameResolver));
            if comma {
                line.extend_from_slice(b", ");
            }
            line.extend_from_slice(&pad(&v, if csv { sp.len_csv } else { sp.len_full }, false));
            comma = true;
        }
        if let Some(c) = custom {
            if comma {
                line.extend_from_slice(b", ");
            }
            line.extend_from_slice(c);
        }
        line.push(b'\n');
        out.write(&line);
    }
}

/// print_brief_sz
pub fn brief_sz(sz: u64) -> String {
    const K: u64 = 1024;
    if sz < K {
        sz.to_string()
    } else if sz < K * K {
        format!("{}K", sz / K)
    } else if sz < K * K * K {
        format!("{}M", sz / (K * K))
    } else if sz < K * K * K * K {
        format!("{}G", sz / (K * K * K))
    } else if sz < K * K * K * K * K {
        format!("{}T", sz / (K * K * K * K))
    } else if sz < K * K * K * K * K * K {
        format!("{}P", sz / (K * K * K * K * K))
    } else {
        format!("{}E", sz / (K * K * K * K * K * K))
    }
}
