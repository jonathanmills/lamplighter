// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/robinhood/rbh_report.c and
// src/common/rbh_misc.c (set_uid_val, set_gid_val, str2date)
// (Copyright (C) CEA/DAM, CeCILL-C).

//! The reports of lux-report.

use lamplighter_config::attrs::*;
use lamplighter_config::cat;
use lamplighter_config::cvt::format_file_size;
use lamplighter_config::logs::{self, LVL_CRIT, LVL_VERB};
use lamplighter_config::logs::LVL_EVENT;
use lamplighter_listmgr::attrset::{AttrSet, StripeInfo, StripeItem};
use lamplighter_listmgr::filter::{Cmp, FValue, Filter, FILTER_FLAG_ALLOW_NULL};
use lamplighter_listmgr::fsinfo::{EntryId, FsInfo};
use lamplighter_listmgr::get::{Iter, IterOpt, RmList};
use lamplighter_listmgr::rc::DB_NOT_EXISTS;
use lamplighter_tools::display::date_str;
use lamplighter_tools::pad;
use lamplighter_tools::eprint;
use lamplighter_listmgr::report::{report_ext, Field, ReportOpt, ReportType, Sort};
use lamplighter_tools::display::{ATTR_INDEX_COUNT, DEV_BSIZE};
use lamplighter_tools::Out;

use crate::*;

/// What --dump* lists.
pub(crate) enum Dump {
    All,
    User(Vec<u8>),
    Group(Vec<u8>),
    Ost(Vec<u8>, Vec<u32>),
    Status(u32, Option<Vec<u8>>),
}

/// WILDCARDS_IN
pub(crate) fn wildcards_in(s: &[u8]) -> bool {
    s.iter().any(|c| b"*?[]{}".contains(c))
}

/// set_uid_val / set_gid_val: the value of a user or group condition (a
/// name, or a number with uid_gid_as_numbers). Err after the message.
/// An unknown name fails (C reads an uninitialised id: doc/RUST-PLAN.md).
pub(crate) fn set_owner_val(r: &Rep, name: &[u8], group: bool) -> Result<FValue, ()> {
    if !r.numbers {
        return Ok(FValue::Str(Some(name.to_vec())));
    }
    let (func, what, id) = if group { ("set_gid_val", "group", "GID") } else { ("set_uid_val", "user", "UID") };
    let crit = |m: Vec<u8>| logs::display(&r.log, LVL_CRIT, func, &m);
    if wildcards_in(name) {
        crit(format!("ERROR: Wilcards not allowed in {what} name").into_bytes());
        return Err(());
    }
    let c = std::ffi::CString::new(lamplighter_config::cstr(name)).map_err(|_| ())?;
    let mut end: *mut libc::c_char = std::ptr::null_mut();
    // SAFETY: strtol on a C string; errno read right after.
    let (v, err, used) = unsafe {
        *libc::__errno_location() = 0;
        let v = libc::strtol(c.as_ptr(), &mut end, 0);
        (v, *libc::__errno_location(), end.offset_from(c.as_ptr()))
    };
    if (err == libc::ERANGE && (v == libc::c_long::MAX || v == libc::c_long::MIN)) || (err != 0 && v == 0) || used == 0 {
        // not a number: a name
        let mut buf = vec![0 as libc::c_char; 4096];
        // SAFETY: valid buffers; the result points into buf.
        let found = unsafe {
            if group {
                let mut gr: libc::group = std::mem::zeroed();
                let mut res: *mut libc::group = std::ptr::null_mut();
                (libc::getgrnam_r(c.as_ptr(), &mut gr, buf.as_mut_ptr(), buf.len(), &mut res) == 0 && !res.is_null())
                    .then_some(gr.gr_gid)
            } else {
                let mut pw: libc::passwd = std::mem::zeroed();
                let mut res: *mut libc::passwd = std::ptr::null_mut();
                (libc::getpwnam_r(c.as_ptr(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut res) == 0 && !res.is_null())
                    .then_some(pw.pw_uid)
            }
        };
        return match found {
            Some(id) => Ok(FValue::Int(id as i32 as i64)),
            None => {
                crit(cat!(format!("couldn't resolve {} for {what} '", if group { "gid" } else { "uid" }), name, b"'"));
                Err(())
            }
        };
    }
    if v < 0 {
        crit(format!("ERROR: Given {id} is negative ({v})").into_bytes());
        return Err(());
    }
    if v > u32::MAX as libc::c_long {
        crit(format!("ERROR: Given {id} is too big ({v})").into_bytes());
        return Err(());
    }
    Ok(FValue::Int(v as i32 as i64))
}

/// str2date: yyyymmdd[HH[MM[SS]]], local time; -1 when invalid
pub(crate) fn str2date(s: &[u8]) -> i64 {
    let digits = |from: usize, n: usize| -> Option<i32> {
        let d: Vec<u8> = s.get(from..)?.iter().take(n).take_while(|c| c.is_ascii_digit()).copied().collect();
        if d.len() < n {
            return None;
        }
        Some(lamplighter_config::cvt::str2int(&d))
    };
    // SAFETY: a zeroed struct tm.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_isdst = -1;
    let Some(y) = digits(0, 4).filter(|&v| v != -1) else { return -1 };
    tm.tm_year = y - 1900;
    let Some(m) = digits(4, 2).filter(|&v| v > 0 && v <= 12) else { return -1 };
    tm.tm_mon = m - 1;
    let Some(d) = digits(6, 2).filter(|&v| v > 0 && v <= 31) else { return -1 };
    tm.tm_mday = d;
    let rest = [(8usize, 23), (10, 59), (12, 59)];
    for (k, (pos, max)) in rest.iter().enumerate() {
        if s.len() <= *pos {
            break;
        }
        let Some(v) = digits(*pos, 2).filter(|&v| v >= 0 && v <= *max) else { return -1 };
        match k {
            0 => tm.tm_hour = v,
            1 => tm.tm_min = v,
            _ => tm.tm_sec = v,
        }
    }
    // SAFETY: a valid struct tm.
    unsafe { libc::mktime(&mut tm) as i64 }
}

/// list2mask
fn list2mask(list: &[u32]) -> AttrMask {
    let mut m = AttrMask::NULL;
    for &i in list {
        if i & ATTR_INDEX_FLG_UNSPEC == 0 && i != ATTR_INDEX_COUNT {
            m.set_index(i);
        }
    }
    m
}

/// _HAVE_FID
fn cfg_fid() -> bool {
    lamplighter_listmgr::fsinfo::EntryId::default().to_str().starts_with('[')
}

/// DataOnOST: does a file have data on an OST (Lustre builds; C's unsigned
/// arithmetic)
fn data_on_ost(size: u64, ost: u32, info: &StripeInfo, items: &[StripeItem]) -> bool {
    if size == 0 {
        return false;
    }
    if size > (info.stripe_count.wrapping_sub(1) as u64).wrapping_mul(info.stripe_size as u64) {
        return true;
    }
    if info.stripe_size == 0 {
        return false;
    }
    let ssz = info.stripe_size as u64;
    let mut blocks = (size / ssz) as u32;
    if size % ssz != 0 {
        blocks = blocks.wrapping_add(1);
    }
    (0..info.stripe_count.min(blocks)).any(|i| items.get(i as usize).map_or(false, |s| s.ost_idx == ost))
}

impl Rep<'_> {
    fn opt(&self, flags: u32) -> ReportOpt {
        ReportOpt { list_count_max: 0, force_no_acct: flags & NO_ACCT != 0 }
    }

    fn count_min_filter(&self, f: &mut Field) {
        if self.count_min != 0 {
            f.filter = Some((Cmp::MoreThan, FValue::Int(self.count_min as i64)));
        }
    }

    fn summary(&self, out: &mut Out, flags: u32, count: u64, size: u64, used: u64) {
        if flags & NOHEADER == 0 {
            out.write(&cat!(format!("\nTotal: {count} entries, volume: {size} bytes ("), format_file_size(size),
                format!("), space used: {used} bytes ("), format_file_size(used), b")\n"));
        }
    }

    /// The common loop of the accounting reports: rows, header once,
    /// totals from the count, size and blocks columns.
    #[allow(clippy::too_many_arguments)]
    fn run_report(&mut self, out: &mut Out, fields: &[Field], filter: Option<&mut Filter>, opt: Option<&ReportOpt>,
                  flags: u32, head: usize, skip_empty: bool, err_msg: &[u8]) {
        let prof = self.profile(flags);
        let numbers = self.numbers;
        let mut it = match report_ext(&mut self.lmgr, &self.schema, fields, prof.as_ref(), filter, opt, numbers) {
            Ok(it) => it,
            Err(_) => {
                self.display(LVL_CRIT, err_msg);
                return;
            }
        };
        let mut header = flags & NOHEADER == 0;
        let (mut count, mut size, mut used) = (0u64, 0u64, 0u64);
        while let Ok(Some((row, p))) = it.next_with_profile(&self.lmgr, numbers) {
            let empty = skip_empty && row[head].biguint() == 0;
            self.disp().report_row(out, fields, if empty { None } else { Some(&row) }, prof.as_ref(),
                prof.as_ref().map(|_| &p), flags & CSV != 0, header, 0);
            header = false;
            count = count.wrapping_add(row[head].biguint());
            size = size.wrapping_add(row[head + 1].biguint());
            used = used.wrapping_add(row[head + 2].biguint().wrapping_mul(DEV_BSIZE));
        }
        self.summary(out, flags, count, size, used);
    }

    /// report_fs_info
    pub fn report_fs_info(&mut self, out: &mut Out, flags: u32) {
        let mut fields = vec![
            Field::new(ATTR_INDEX_TYPE, ReportType::GroupBy, if flags & REVERSE != 0 { Sort::Desc } else { Sort::Asc }),
            Field::new(ATTR_INDEX_COUNT, ReportType::Count, Sort::None),
            Field::new(ATTR_INDEX_SIZE, ReportType::Sum, Sort::None),
            Field::new(ATTR_INDEX_BLOCKS, ReportType::Sum, Sort::None),
            Field::new(ATTR_INDEX_SIZE, ReportType::Min, Sort::None),
            Field::new(ATTR_INDEX_SIZE, ReportType::Max, Sort::None),
            Field::new(ATTR_INDEX_SIZE, ReportType::Avg, Sort::None),
        ];
        self.count_min_filter(&mut fields[1]);
        let mut filter = None;
        if self.mk_global_filters(out, &mut filter, flags & NOHEADER == 0).is_err() {
            self.display(LVL_CRIT, b"ERROR: Failed to build filter");
            return;
        }
        let opt = self.opt(flags);
        self.run_report(out, &fields, filter.as_mut(), Some(&opt), flags, 1, true,
            b"ERROR: Could not retrieve filesystem stats from database.");
    }

    /// report_usergroup_info
    pub fn report_usergroup_info(&mut self, out: &mut Out, name: Option<&[u8]>, flags: u32) {
        let sort = if flags & REVERSE != 0 { Sort::Desc } else { Sort::Asc };
        let mut fields = Vec::new();
        if flags & GROUP == 0 {
            fields.push(Field::new(ATTR_INDEX_UID, ReportType::GroupBy, sort));
        }
        if flags & (GROUP | SPLITUSERGROUP) != 0 {
            fields.push(Field::new(ATTR_INDEX_GID, ReportType::GroupBy, sort));
            if flags & GROUP != 0 && flags & SPLITUSERGROUP != 0 {
                fields.push(Field::new(ATTR_INDEX_UID, ReportType::GroupBy, sort));
            }
        }
        if flags & SPLITUSERPROJ != 0 {
            fields.push(Field::new(ATTR_INDEX_PROJID, ReportType::GroupBy, sort));
        }
        fields.push(Field::new(ATTR_INDEX_TYPE, ReportType::GroupBy, sort));
        let head = fields.len();
        let mut count = Field::new(ATTR_INDEX_COUNT, ReportType::Count, Sort::None);
        self.count_min_filter(&mut count);
        fields.push(count);
        fields.push(Field::new(ATTR_INDEX_SIZE, ReportType::Sum, Sort::None));
        fields.push(Field::new(ATTR_INDEX_BLOCKS, ReportType::Sum, Sort::None));
        fields.push(Field::new(ATTR_INDEX_SIZE, ReportType::Min, Sort::None));
        fields.push(Field::new(ATTR_INDEX_SIZE, ReportType::Max, Sort::None));
        fields.push(Field::new(ATTR_INDEX_SIZE, ReportType::Avg, Sort::None));
        let opt = self.opt(flags);
        let mut filter: Option<Filter> = None;
        if let Some(n) = name {
            let group = flags & GROUP != 0;
            let Ok(v) = set_owner_val(self, n, group) else { return };
            let idx = if group { ATTR_INDEX_GID } else { ATTR_INDEX_UID };
            let mut f = Filter::default();
            let log = self.log.clone();
            let _ = f.add(&log, idx, if wildcards_in(n) { Cmp::Like } else { Cmp::Equal }, v, 0);
            filter = Some(f);
        }
        if self.mk_global_filters(out, &mut filter, flags & NOHEADER == 0).is_err() {
            self.display(LVL_CRIT, b"ERROR: Failed to build filter");
            return;
        }
        self.run_report(out, &fields, filter.as_mut(), Some(&opt), flags, head, false,
            b"ERROR: Could not retrieve user stats from database.");
    }

    /// report_groupby (fileclasses, projects)
    pub fn report_groupby(&mut self, out: &mut Out, attr: u32, flags: u32) {
        let fields = vec![
            Field::new(attr, ReportType::GroupBy, Sort::Asc),
            Field::new(ATTR_INDEX_COUNT, ReportType::Count, Sort::None),
            Field::new(ATTR_INDEX_SIZE, ReportType::Sum, Sort::None),
            Field::new(ATTR_INDEX_BLOCKS, ReportType::Sum, Sort::None),
            Field::new(ATTR_INDEX_SIZE, ReportType::Min, Sort::None),
            Field::new(ATTR_INDEX_SIZE, ReportType::Max, Sort::None),
            Field::new(ATTR_INDEX_SIZE, ReportType::Avg, Sort::None),
        ];
        let mut filter = Some(Filter::default());
        if self.mk_global_filters(out, &mut filter, flags & NOHEADER == 0).is_err() {
            self.display(LVL_CRIT, b"ERROR: Failed to build filter");
            return;
        }
        // the report's options, -F included (C passed none; fixed. The
        // fileclass and project groupings never use the accounting table,
        // so the result is the same)
        let opt = self.opt(flags);
        self.run_report(out, &fields, filter.as_mut(), Some(&opt), flags, 1, false,
            b"ERROR: Could not retrieve class information from database.");
    }

    /// report_status_info
    pub fn report_status_info(&mut self, out: &mut Out, smi: u32, val: Option<&[u8]>, flags: u32) {
        let mut fields = vec![
            Field::new(ATTR_INDEX_FLG_STATUS | smi, ReportType::GroupBy, Sort::Asc),
            Field::new(ATTR_INDEX_TYPE, ReportType::GroupBy, Sort::Asc),
            Field::new(ATTR_INDEX_COUNT, ReportType::Count, Sort::None),
            Field::new(ATTR_INDEX_SIZE, ReportType::Sum, Sort::None),
            Field::new(ATTR_INDEX_BLOCKS, ReportType::Sum, Sort::None),
            Field::new(ATTR_INDEX_SIZE, ReportType::Min, Sort::None),
            Field::new(ATTR_INDEX_SIZE, ReportType::Max, Sort::None),
            Field::new(ATTR_INDEX_SIZE, ReportType::Avg, Sort::None),
        ];
        self.count_min_filter(&mut fields[2]);
        let mut filter = Some(Filter::default());
        if let Some(v) = val {
            let log = self.log.clone();
            let fl = if v.is_empty() { FILTER_FLAG_ALLOW_NULL } else { 0 };
            let _ = filter.as_mut().expect("set").add(&log, ATTR_INDEX_FLG_STATUS | smi, Cmp::Equal,
                FValue::Str(Some(v.to_vec())), fl);
        }
        if self.mk_global_filters(out, &mut filter, flags & NOHEADER == 0).is_err() {
            self.display(LVL_CRIT, b"ERROR: Failed to build filter");
            return;
        }
        let opt = self.opt(flags);
        self.run_report(out, &fields, filter.as_mut(), Some(&opt), flags, 2, false,
            b"ERROR: Could not retrieve status information from database.");
    }

    /// TryId2path: the path of an id, when the filesystem is there
    fn try_id2path(&mut self, id: &EntryId) -> Option<Vec<u8>> {
        if self.resolvable.is_none() {
            self.resolvable = Some(false);
            if self.lmgr.get_var("FS_Path").is_err() {
                return None;
            }
            // InitFS (again, if it failed at start)
            if !self.fs_ok {
                if let Ok(f) = FsInfo::init(&self.log, &self.g) {
                    self.fs = f;
                    self.fs_ok = true;
                }
            }
            if !self.fs_ok {
                return None;
            }
            self.resolvable = Some(true);
        }
        if self.resolvable != Some(true) {
            return None;
        }
        if let Some((rc, p)) = self.fs.fid2path(&self.log, id) {
            return (rc == 0).then_some(p);
        }
        let root = self.g.fs_path.clone();
        match lamplighter_tools::path2id(&self.log, &self.fs, &root) {
            Ok(rid) if rid == *id => Some(root),
            _ => None,
        }
    }

    /// ResolvName: a name for an entry with no path in the database
    fn resolv_name(&mut self, id: &EntryId, a: &mut AttrSet) -> Vec<u8> {
        if a.has(ATTR_INDEX_FULLPATH) {
            return a.fullpath.clone();
        }
        if let Some(p) = self.try_id2path(id) {
            a.fullpath = p;
            a.mask.set_index(ATTR_INDEX_FULLPATH);
            if let Some(st) = lamplighter_tools::lstat(&a.fullpath) {
                lamplighter_listmgr::attrset::stat2attrs(&st, a, self.numbers, self.g.last_access_only_atime);
            }
            return a.fullpath.clone();
        }
        if a.has(ATTR_INDEX_PARENT_ID) && a.has(ATTR_INDEX_NAME) {
            let pid = a.parent_id;
            if let Some(pp) = self.try_id2path(&pid) {
                let mut full = cat!(pp, b"/", a.name);
                if full.len() >= 4096 {
                    self.display(LVL_EVENT, &cat!(b"ERROR: Entry '", pp, b"/", a.name, b"' truncated"));
                    full.truncate(4095);
                }
                a.fullpath = full.clone();
                return full;
            }
            return cat!(pid.to_str(), b"/", a.name);
        }
        id.to_str().into_bytes()
    }

    /// print_attr_values for a list of entries from an iterator
    #[allow(clippy::too_many_arguments)]
    fn iterate(&mut self, out: &mut Out, list: &[u32], mut filter: Filter, sort: Option<(u32, Sort)>, opt: Option<IterOpt>,
               flags: u32, rank: bool, resolve: bool, err_msg: &[u8]) {
        let mask = list2mask(list);
        let numbers = self.numbers;
        let mut it = match Iter::new_ext(&mut self.lmgr, &self.schema, Some(&mut filter), sort, opt, mask, numbers) {
            Ok(it) => it,
            Err(_) => {
                self.display(LVL_CRIT, err_msg);
                return;
            }
        };
        let csv = flags & CSV != 0;
        if flags & NOHEADER == 0 {
            self.disp().print_attr_list(out, rank, list, csv, None);
        }
        let mut index = 0;
        while let Ok(Some((id, mut a))) = it.next(&mut self.lmgr, &self.schema, numbers) {
            index += 1;
            self.print_entry(out, if rank { index } else { 0 }, list, &mut a, &id, csv, resolve, None);
        }
    }

    /// print_attr_values, with ResolvName when asked
    #[allow(clippy::too_many_arguments)]
    fn print_entry(&mut self, out: &mut Out, rank: i32, list: &[u32], a: &mut AttrSet, id: &EntryId, csv: bool,
                   resolve: bool, custom: Option<&[u8]>) {
        // the path first: ResolvName may set attributes printed after it
        let mut line = Vec::new();
        let mut comma = false;
        if rank != 0 {
            line.extend_from_slice(format!("{rank:4}").as_bytes());
            comma = true;
        }
        for &i in list {
            let sp = self.disp().spec(i);
            let v = if i == ATTR_INDEX_FULLPATH && !a.has(ATTR_INDEX_FULLPATH) && resolve {
                self.resolv_name(id, a)
            } else {
                self.disp().attr2str(a, id, i, csv, None)
            };
            if comma {
                line.extend_from_slice(b", ");
            }
            line.extend_from_slice(&lamplighter_tools::pad(&v, if csv { sp.len_csv } else { sp.len_full }, false));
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

    /// report_topdirs
    pub fn report_topdirs(&mut self, out: &mut Out, count: u32, flags: u32) {
        let list = [ATTR_INDEX_FULLPATH, ATTR_INDEX_DIRCOUNT, ATTR_INDEX_AVGSIZE, ATTR_INDEX_UID, ATTR_INDEX_GID,
                    ATTR_INDEX_LAST_MOD];
        let mut filter = Some(Filter::default());
        if self.count_min != 0 {
            let log = self.log.clone();
            let _ = filter.as_mut().expect("set").add(&log, ATTR_INDEX_DIRCOUNT, Cmp::MoreThan,
                FValue::Int(self.count_min as i64), 0);
        }
        if self.mk_global_filters(out, &mut filter, flags & NOHEADER == 0).is_err() {
            self.display(LVL_CRIT, b"ERROR: Failed to build filter");
            return;
        }
        let attr = if flags & BY_AVGSIZE != 0 {
            ATTR_INDEX_AVGSIZE
        } else if flags & BY_SZRATIO == 0 {
            ATTR_INDEX_DIRCOUNT
        } else {
            self.display(lamplighter_config::logs::LVL_MAJOR, b"WARNING: sorting directories by size-ratio is not supported");
            ATTR_INDEX_DIRCOUNT
        };
        let order = if flags & REVERSE != 0 { Sort::Asc } else { Sort::Desc };
        self.iterate(out, &list, filter.expect("set"), Some((attr, order)),
            Some(IterOpt { list_count_max: count, allow_no_attr: true, cursor: None }), flags, true, true,
            b"ERROR: Could not retrieve top directories from database.");
    }

    /// report_topsize
    pub fn report_topsize(&mut self, out: &mut Out, count: u32, flags: u32) {
        let list = [ATTR_INDEX_FULLPATH, ATTR_INDEX_SIZE, ATTR_INDEX_UID, ATTR_INDEX_GID, ATTR_INDEX_LAST_ACCESS,
                    ATTR_INDEX_LAST_MOD, ATTR_INDEX_FILECLASS, ATTR_INDEX_STRIPE_INFO, ATTR_INDEX_STRIPE_ITEMS];
        let log = self.log.clone();
        let mut f = Filter::default();
        let _ = f.add(&log, ATTR_INDEX_TYPE, Cmp::Equal, FValue::Str(Some(b"file".to_vec())), 0);
        let mut filter = Some(f);
        if self.mk_global_filters(out, &mut filter, flags & NOHEADER == 0).is_err() {
            self.display(LVL_CRIT, b"ERROR: Failed to build filter");
            return;
        }
        let order = if flags & REVERSE != 0 { Sort::Asc } else { Sort::Desc };
        self.iterate(out, &list, filter.expect("set"), Some((ATTR_INDEX_SIZE, order)),
            Some(IterOpt { list_count_max: count, allow_no_attr: false, cursor: None }), flags, true, false,
            b"ERROR: Could not retrieve top file size from database.");
    }

    /// report_oldest
    pub fn report_oldest(&mut self, out: &mut Out, dirs: bool, count: u32, flags: u32) {
        let list: Vec<u32> = if dirs {
            vec![ATTR_INDEX_FULLPATH, ATTR_INDEX_UID, ATTR_INDEX_GID, ATTR_INDEX_LAST_MOD]
        } else {
            vec![ATTR_INDEX_FULLPATH, ATTR_INDEX_UID, ATTR_INDEX_GID, ATTR_INDEX_LAST_ACCESS, ATTR_INDEX_LAST_MOD,
                 ATTR_INDEX_SIZE, ATTR_INDEX_BLOCKS, ATTR_INDEX_STRIPE_INFO, ATTR_INDEX_STRIPE_ITEMS]
        };
        let log = self.log.clone();
        let mut f = Filter::default();
        if dirs {
            let _ = f.add(&log, ATTR_INDEX_DIRCOUNT, Cmp::Equal, FValue::Int(0), 0);
        }
        let _ = f.add(&log, ATTR_INDEX_TYPE, Cmp::Equal, FValue::Str(Some(if dirs { b"dir".to_vec() } else { b"file".to_vec() })), 0);
        let mut filter = Some(f);
        if self.mk_global_filters(out, &mut filter, flags & NOHEADER == 0).is_err() {
            self.display(LVL_CRIT, b"ERROR: Failed to build filter");
            return;
        }
        if !cfg_fid() {
            // only entries that are not invalid
            let _ = filter.as_mut().expect("set").add(&log, ATTR_INDEX_INVALID, Cmp::NotEqual, FValue::Int(1), 0);
        }
        let attr = if dirs { ATTR_INDEX_LAST_MOD } else { ATTR_INDEX_LAST_ACCESS };
        let order = if flags & REVERSE != 0 { Sort::Desc } else { Sort::Asc };
        self.iterate(out, &list, filter.expect("set"), Some((attr, order)),
            Some(IterOpt { list_count_max: count, allow_no_attr: false, cursor: None }), flags, true, false,
            b"ERROR: Could not retrieve top purge list from database.");
    }

    /// report_topuser
    pub fn report_topuser(&mut self, out: &mut Out, count: u32, flags: u32) {
        let mut fields = vec![
            Field::new(ATTR_INDEX_UID, ReportType::GroupBy, Sort::None),
            Field::new(ATTR_INDEX_SIZE, ReportType::Sum, Sort::Desc),
            Field::new(ATTR_INDEX_BLOCKS, ReportType::Sum, Sort::None),
            Field::new(ATTR_INDEX_COUNT, ReportType::Count, Sort::None),
            Field::new(ATTR_INDEX_SIZE, ReportType::Min, Sort::None),
            Field::new(ATTR_INDEX_SIZE, ReportType::Max, Sort::None),
            Field::new(ATTR_INDEX_SIZE, ReportType::Avg, Sort::None),
        ];
        let rev = if flags & REVERSE != 0 { Sort::Asc } else { Sort::Desc };
        if flags & REVERSE != 0 {
            fields[1].sort = Sort::Asc;
        }
        if flags & BY_COUNT != 0 {
            fields[1].sort = Sort::None;
            fields[3].sort = rev;
        } else if flags & BY_AVGSIZE != 0 {
            fields[1].sort = Sort::None;
            fields[6].sort = rev;
        }
        let mut filter: Option<Filter> = None;
        if flags & BY_COUNT == 0 {
            // size reports: files only
            let log = self.log.clone();
            let mut f = Filter::default();
            let _ = f.add(&log, ATTR_INDEX_TYPE, Cmp::Equal, FValue::Str(Some(b"file".to_vec())), 0);
            filter = Some(f);
        }
        if self.mk_global_filters(out, &mut filter, flags & NOHEADER == 0).is_err() {
            self.display(LVL_CRIT, b"ERROR: Failed to build filter");
            return;
        }
        self.count_min_filter(&mut fields[3]);
        let opt = ReportOpt { list_count_max: count, force_no_acct: flags & NO_ACCT != 0 };
        let prof = self.profile(flags);
        let numbers = self.numbers;
        let mut it = match report_ext(&mut self.lmgr, &self.schema, &fields, prof.as_ref(), filter.as_mut(), Some(&opt), numbers) {
            Ok(it) => it,
            Err(_) => {
                self.display(LVL_CRIT, b"ERROR: Could not retrieve top space consumers from database.");
                return;
            }
        };
        let mut rank = 1;
        while let Ok(Some((row, p))) = it.next_with_profile(&self.lmgr, numbers) {
            self.disp().report_row(out, &fields, Some(&row), prof.as_ref(), prof.as_ref().map(|_| &p), flags & CSV != 0,
                rank == 1 && flags & NOHEADER == 0, rank);
            rank += 1;
        }
    }

    /// report_entry
    pub fn report_entry(&mut self, out: &mut Out, entry: &[u8], flags: u32) {
        let csv = flags & CSV != 0;
        let id = match lamplighter_tools::scan_sfid(entry) {
            Some(id) => id,
            None => {
                if !self.fs_ok {
                    match FsInfo::init(&self.log, &self.g) {
                        Ok(f) => {
                            self.fs = f;
                            self.fs_ok = true;
                        }
                        Err(rc) => eprint(&cat!(b"Warning: cannot access the filesystem to get entry id: ",
                            lamplighter_tools::strerror(-rc), b"\n")),
                    }
                }
                match lamplighter_tools::path2id(&self.log, &self.fs, entry) {
                    Ok(id) => id,
                    Err(rc) => {
                        eprint(&cat!(b"Couldn't get id for ", entry, b": ", lamplighter_tools::strerror(-rc), b"\n,"));
                        return;
                    }
                }
            }
        };
        if csv {
            out.write(&cat!(b"id, ", id.to_str(), b"\n"));
        } else {
            out.write(&cat!(lamplighter_tools::pad(b"id", 15, true), b": \t", id.to_str(), b"\n"));
        }
        let mut a = AttrSet { mask: AttrMask { std: !0, status: !0, sm_info: !0 }, ..AttrSet::default() };
        let numbers = self.numbers;
        if lamplighter_listmgr::get::get(&mut self.lmgr, &self.schema, &id, &mut a, numbers).is_err() {
            return;
        }
        let mut cookie = -1;
        while let Some(i) = self.schema.attr_index_iter(0, &mut cookie) {
            if !a.has(i) || self.disp().len(i, csv) == 1 {
                continue;
            }
            let name = self.disp().name(i);
            let v = self.disp().attr2str(&mut a, &id, i, csv, None);
            if csv {
                out.write(&cat!(name, b", ", v, b"\n"));
            } else {
                out.write(&cat!(lamplighter_tools::pad(&name, 15, true), b": \t", v, b"\n"));
            }
        }
    }

    /// dump_entries
    pub fn dump_entries(&mut self, out: &mut Out, what: Dump, flags: u32) {
        let csv = flags & CSV != 0;
        let list: Vec<u32> = match &what {
            Dump::Ost(..) => vec![ATTR_INDEX_TYPE, ATTR_INDEX_SIZE, ATTR_INDEX_FULLPATH, ATTR_INDEX_STRIPE_INFO,
                                  ATTR_INDEX_STRIPE_ITEMS],
            Dump::Status(smi, _) => vec![ATTR_INDEX_TYPE, ATTR_INDEX_FLG_STATUS | smi, ATTR_INDEX_SIZE, ATTR_INDEX_UID,
                                         ATTR_INDEX_GID, ATTR_INDEX_FILECLASS, ATTR_INDEX_FULLPATH],
            _ => {
                let mut l = vec![ATTR_INDEX_TYPE, ATTR_INDEX_SIZE, ATTR_INDEX_UID, ATTR_INDEX_GID, ATTR_INDEX_FILECLASS];
                for i in 0..self.schema.reg.instances.len() as u32 {
                    l.push(ATTR_INDEX_FLG_STATUS | i);
                }
                l.push(ATTR_INDEX_FULLPATH);
                l
            }
        };
        let mut filter = Some(Filter::default());
        if self.mk_global_filters(out, &mut filter, flags & NOHEADER == 0).is_err() {
            self.display(LVL_CRIT, b"ERROR: Failed to build filter");
            return;
        }
        let log = self.log.clone();
        let mut f = filter.expect("set");
        match &what {
            Dump::All => {}
            Dump::User(u) | Dump::Group(u) => {
                let group = matches!(what, Dump::Group(_));
                let Ok(v) = set_owner_val(self, u, group) else { return };
                let _ = f.add(&log, if group { ATTR_INDEX_GID } else { ATTR_INDEX_UID },
                    if wildcards_in(u) { Cmp::Like } else { Cmp::Equal }, v, 0);
            }
            Dump::Ost(_, set) => {
                let (c, v) = if set.len() == 1 { (Cmp::Equal, FValue::Int(set[0] as i64)) } else { (Cmp::In, FValue::List(set.clone())) };
                let _ = f.add(&log, ATTR_INDEX_STRIPE_ITEMS, c, v, 0);
            }
            Dump::Status(smi, v) => {
                let v = v.clone().unwrap_or_default();
                let fl = if v.is_empty() { FILTER_FLAG_ALLOW_NULL } else { 0 };
                let _ = f.add(&log, ATTR_INDEX_FLG_STATUS | smi, Cmp::Equal, FValue::Str(Some(v)), fl);
            }
        }
        let mask = list2mask(&list);
        let numbers = self.numbers;
        let mut it = match Iter::new_ext(&mut self.lmgr, &self.schema, Some(&mut f), None, None, mask, numbers) {
            Ok(it) => it,
            Err(_) => {
                self.display(LVL_CRIT, b"ERROR: Could not dump entries from database.");
                return;
            }
        };
        let custom: Option<Vec<u8>> = match &what {
            Dump::Ost(s, set) => Some(if set.len() == 1 {
                format!("data_on_ost{}", set[0]).into_bytes()
            } else {
                cat!(b"data_on_ost[", s, b"]")
            }),
            _ => None,
        };
        if flags & NOHEADER == 0 {
            self.disp().print_attr_list(out, false, &list, csv, custom.as_deref());
        }
        let (mut count, mut size) = (0u64, 0u64);
        while let Ok(Some((id, mut a))) = it.next(&mut self.lmgr, &self.schema, numbers) {
            count += 1;
            size = size.wrapping_add(a.size);
            match &what {
                Dump::Ost(_, set) => {
                    let has = if !a.has(ATTR_INDEX_SIZE) || !a.has(ATTR_INDEX_STRIPE_INFO) || !a.has(ATTR_INDEX_STRIPE_ITEMS) {
                        "?"
                    } else if set.iter().any(|&o| data_on_ost(a.size, o, &a.stripe_info, &a.stripe_items)) {
                        "yes"
                    } else {
                        "no"
                    };
                    let c = custom.as_ref().expect("set");
                    let v = lamplighter_tools::pad(has.as_bytes(), c.len(), false);
                    self.print_entry(out, 0, &list, &mut a, &id, csv, false, Some(&v));
                }
                _ => self.print_entry(out, 0, &list, &mut a, &id, csv, false, None),
            }
        }
        if flags & NOHEADER == 0 {
            out.write(&cat!(format!("\nTotal: {count} entries, {size} bytes ("), format_file_size(size), b")\n"));
        }
    }

    // ---- stage 4c ----

    /// getvar_helper: a variable, or "unknown"/"error" with Err
    fn getvar(&mut self, name: &str) -> (Result<(), i32>, Vec<u8>) {
        match self.lmgr.get_var(name) {
            Ok(v) => (Ok(()), v),
            Err(DB_NOT_EXISTS) => {
                self.display(LVL_VERB, format!("WARNING variable {name} not in database").as_bytes());
                (Err(DB_NOT_EXISTS), b"unknown".to_vec())
            }
            Err(rc) => {
                self.display(LVL_CRIT, format!("ERROR {rc} retrieving variable {name} from database").as_bytes());
                (Err(rc), b"error".to_vec())
            }
        }
    }

    /// display_policy_stats
    fn display_policy_stats(&mut self, out: &mut Out, name: &[u8], flags: u32) {
        let csv = flags & CSV != 0;
        let n = String::from_utf8_lossy(name).into_owned();
        if !csv {
            out.write(format!("\nPolicy '{n}':\n").as_bytes());
        }
        let (rc, buff) = self.getvar(&format!("{n}_start_current"));
        if rc.is_err() {
            out.write(if csv { format!("{n}, not running\n") } else { "    No current run\n".to_string() }.as_bytes());
        } else {
            let ts1 = str2int(&buff);
            if ts1 > 0 {
                let (_, trig) = self.getvar(&format!("{n}_trigger_current"));
                let date = date_str(ts1 as u32);
                if !csv {
                    out.write(&cat!(b"    Current run started on ", date, b": ", trig, b"\n"));
                } else {
                    out.write(&cat!(format!("{n}, running\n{n}_current_run_start, "), date, format!("\n{n}_current_run_trigger, "),
                        trig, b"\n"));
                }
            }
        }
        let (rc, buff) = self.getvar(&format!("{n}_start"));
        let ts1 = str2int(&buff);
        if rc.is_ok() && ts1 > 0 {
            let date = date_str(ts1 as u32);
            let (_, trig) = self.getvar(&format!("{n}_trigger"));
            let (rc2, b2) = self.getvar(&format!("{n}_end"));
            let ts2 = str2int(&b2);
            let (date2, dur) = if rc2.is_ok() && ts2 > 0 {
                (date_str(ts2 as u32), (ts2 - ts1) as i64)
            } else {
                (b"unknown".to_vec(), -1)
            };
            let (_, status) = self.getvar(&format!("{n}_status"));
            if !csv {
                out.write(&cat!(b"    Last complete run: ", trig, b"\n        - Started on ", date, b"\n"));
                if dur != -1 {
                    out.write(&cat!(b"        - Finished on ", date2, b" (duration: ", format_duration(dur), b")\n",
                        b"        - Summary: ", status, b"\n"));
                }
            } else {
                out.write(&cat!(format!("{n}_last_run_start, "), date, format!("\n{n}_last_run_end, "), date2,
                    format!("\n{n}_last_run_trigger, "), trig, format!("\n{n}_last_run_summary, "), status, b"\n"));
            }
        }
    }

    /// read_int64_helper
    fn read_int64(&self, s: &[u8]) -> i64 {
        let v = str2bigint(s);
        if v == -1 {
            self.display(LVL_CRIT, &cat!(b"Warning: invalid int64 value from DB: '", s, b"'"));
            return 0;
        }
        v
    }

    /// str2timeval: "sec.usec"
    fn timeval(&self, s: &[u8]) -> (i64, i64) {
        let mut it = s.split(|&c| c == b'.').filter(|t| !t.is_empty());
        let sec = it.next().map_or(0, |t| self.read_int64(t));
        let usec = it.next().map_or(0, |t| self.read_int64(t));
        (sec, usec)
    }

    /// display_rec_stats: Err(-ENOENT) when the MDT has no such variable
    fn display_rec_stats(&mut self, out: &mut Out, name: &str, prefix: &str, index: u32, flags: u32) -> Result<(), i32> {
        let value = match self.lmgr.get_var(&format!("{prefix}_MDT{index:04X}")) {
            Ok(v) => v,
            Err(DB_NOT_EXISTS) => return Err(-libc::ENOENT),
            Err(_) => return Err(-libc::EIO),
        };
        // rec_id:rec_time:step_time
        let mut it = value.split(|&c| c == b':').filter(|t| !t.is_empty());
        let rec_id = it.next().map_or(0, |t| self.read_int64(t)) as u64;
        let tv_rec = it.next().map_or((0, 0), |t| self.timeval(t));
        let tv_step = it.next().map_or((0, 0), |t| self.timeval(t));
        if flags & CSV != 0 {
            out.write(format!("MDT{index:04X}, {name}, rec_id={rec_id}, rec_time={}.{:06}, step_time={}.{:06}\n",
                tv_rec.0, tv_rec.1, tv_step.0, tv_step.1).as_bytes());
        } else {
            if flags & NOHEADER == 0 {
                out.write(format!("Changelog stats for MDT{index:04X}:\n").as_bytes());
            }
            out.write(&cat!(format!("    {name} record: rec_id={rec_id}, rec_time="), date_str(tv_rec.0 as u32),
                format!(".{:06}, step_time=", tv_rec.1), date_str(tv_step.0 as u32), format!(".{:06}\n", tv_step.1)));
        }
        Ok(())
    }

    /// display_cl_type_stats
    fn display_cl_type_stats(&mut self, out: &mut Out, index: u32, flags: u32) {
        let csv = flags & CSV != 0;
        if flags & NOHEADER == 0 {
            if !csv {
                out.write(format!("    Changelog stats per type (MDT{index:04X}):\n").as_bytes());
                out.write(format!("        {:>5}  {:>15} \t({})\t({})\n", "type", "total", "diff", "rate").as_bytes());
            } else {
                out.write(format!("{:>7}, {:>11}, {:>12}, {:>8}, {}\n", "mdt", "record_type", "total", "diff",
                    "rate (ops/sec)").as_bytes());
            }
        }
        let interval = match self.lmgr.get_var(&format!("CL_DiffInt_MDT{index:04X}")) {
            Ok(v) => str2int(&v) as i64,
            Err(_) => 0,
        };
        for t in CL_TYPES {
            let value = match self.lmgr.get_var(&format!("CL_Count_MDT{index:04X}_{t}")) {
                Ok(v) => v,
                Err(DB_NOT_EXISTS) => b"0".to_vec(),
                Err(_) => b"db_error".to_vec(),
            };
            let (diff, rate) = match (interval > 0).then(|| self.lmgr.get_var(&format!("CL_Diff_MDT{index:04X}_{t}"))) {
                Some(Ok(d)) => {
                    let diff = str2bigint(&d) as u64;
                    (diff, diff as f64 / interval as f64)
                }
                _ => (0, 0.0),
            };
            let f2 = |w: &[u8]| lamplighter_config::cvt::fmt_f64(w, rate);
            if csv {
                out.write(&cat!(format!("MDT{index:04X}, {t:>11}, "), pad(&value, 12, false), format!(", {diff:>8}, "),
                    f2(b"%8.2f\0"), b"\n"));
            } else if diff != 0 {
                out.write(&cat!(format!("        {t:>5}: "), pad(&value, 15, false), format!(" \t(+{diff})\t("),
                    f2(b"%.2f\0"), b"/sec)\n"));
            } else if self.read_int64(&value) > 0 {
                out.write(&cat!(format!("        {t:>5}: "), pad(&value, 15, false), b"\n"));
            }
        }
        if !csv {
            out.write(b"\n");
        }
    }

    /// display_changelog_stats
    fn display_changelog_stats(&mut self, out: &mut Out, index: u32, flags: u32) -> Result<(), i32> {
        self.display_rec_stats(out, "last_read", "CL_LastRead", index, flags)?;
        self.display_rec_stats(out, "last_pushed", "CL_LastPushed", index, flags | NOHEADER)?;
        self.display_rec_stats(out, "last_committed", "CL_LastCommit", index, flags | NOHEADER)?;
        let rc = self.display_rec_stats(out, "last_cleared", "CL_LastCleared", index, flags | NOHEADER);
        self.display_cl_type_stats(out, index, flags);
        rc
    }

    /// report_activity
    pub fn report_activity(&mut self, out: &mut Out, flags: u32) {
        let csv = flags & CSV != 0;
        if !csv {
            out.write(b"\nFilesystem scan activity:\n\n");
        }
        // previous scan
        if let (Ok(()), v) = self.getvar("PrevScanStartTime") {
            let ts = str2int(&v) as i64;
            if ts >= 0 {
                let date = date_str(ts as u32);
                if !csv {
                    out.write(&cat!(b"    Previous filesystem scan:\n            start:           ", date, b"\n"));
                } else {
                    out.write(&cat!(b"previous_scan_start, ", date, b"\n"));
                }
                if let (Ok(()), v2) = self.getvar("PrevScanEndTime") {
                    let ts2 = str2int(&v2) as i64;
                    if ts2 >= ts {
                        let dur = (ts2 - ts) as i32;
                        if !csv {
                            out.write(&cat!(b"            duration:        ", format_duration(dur as i64), b"\n\n"));
                        } else {
                            out.write(format!("previous_scan_duration, {dur} sec\n").as_bytes());
                        }
                    }
                }
            }
        }
        // last scan
        let (rc, status) = self.getvar("LastScanStatus");
        let running = status == b"running";
        match rc {
            Ok(()) => {
                if !csv {
                    out.write(&cat!(b"    Last filesystem scan:\n            status:          ", status, b"\n"));
                } else {
                    out.write(&cat!(b"last_scan_status, ", status, b"\n"));
                }
            }
            Err(DB_NOT_EXISTS) => out.write(if csv { &b"last_scan_status, no scan done\n"[..] } else {
                b"    Filesystem has never been scanned\n" }),
            Err(_) => {}
        }
        let ts = match self.getvar("LastScanStartTime") {
            (Ok(()), v) => str2int(&v) as i64,
            _ => -1,
        };
        let now = || {
            // SAFETY: time(NULL)
            unsafe { libc::time(std::ptr::null_mut()) as i64 }
        };
        if ts > 0 {
            let date = date_str(ts as u32);
            if csv {
                out.write(&cat!(b"last_scan_start, ", date, b"\n"));
            } else if running {
                let ago = (now() - ts) as i32;
                out.write(&cat!(b"            start:           ", date, b" (", format_duration(ago as i64), b" ago)\n"));
            } else {
                out.write(&cat!(b"            start:           ", date, b"\n"));
            }
        }
        if running {
            if let (Ok(()), v) = self.getvar("LastScanLastActionTime") {
                let ts2 = str2int(&v) as i64;
                if ts2 > 0 {
                    let date = date_str(ts2 as u32);
                    if csv {
                        out.write(&cat!(b"last_action_time, ", date, b"\n"));
                    } else {
                        let ago = (now() - ts2) as i32;
                        out.write(&cat!(b"            last action:     ", date, b" (", format_duration(ago as i64), b" ago)\n"));
                    }
                }
            }
        }
        if let (Ok(()), v) = self.getvar("LastScanEndTime") {
            let ts2 = str2int(&v) as i64;
            if ts2 >= ts {
                let date = date_str(ts2 as u32);
                out.write(&if csv { cat!(b"last_scan_end, ", date, b"\n") } else { cat!(b"            end:             ", date, b"\n") });
                if ts > 0 {
                    let dur = (ts2 - ts) as i32;
                    if csv {
                        out.write(format!("last_scan_duration, {dur} sec\n").as_bytes());
                    } else {
                        out.write(&cat!(b"            duration:        ", format_duration(dur as i64), b"\n"));
                    }
                }
            }
        }
        if let (Ok(()), v) = self.getvar("LastScanEntriesScanned") {
            if !csv {
                out.write(b"\n         Statistics:\n");
            }
            out.write(&if csv { cat!(b"entries_scanned, ", v, b"\n") } else { cat!(b"            entries scanned: ", v, b"\n") });
            let (_, e) = self.getvar("LastScanErrors");
            if csv {
                out.write(&cat!(b"scan_errors, ", e, b"\n"));
            } else if e != b"0" {
                out.write(&cat!(b"            errors:          ", e, b"\n"));
            }
            let (_, t) = self.getvar("LastScanTimeouts");
            if csv {
                out.write(&cat!(b"scan_timeouts, ", t, b"\n"));
            } else if t != b"0" {
                out.write(&cat!(b"            timeouts:        ", t, b"\n"));
            }
            let (_, nt) = self.getvar("LastScanNbThreads");
            let nb_threads = lamplighter_config::cvt::str2int_atoi(&nt);
            out.write(if csv { format!("scan_nb_threads, {nb_threads}\n") } else {
                format!("            # threads:       {nb_threads}\n") }.as_bytes());
            let (_, av) = self.getvar("LastScanAvgMsPerEntry");
            let avg = atof(&av);
            let speed = if avg > 0.0 { (1000.0 / avg) * nb_threads as f64 } else { 0.0 };
            let sp = lamplighter_config::cvt::fmt_f64(b"%.2f\0", speed);
            out.write(&if csv { cat!(b"scan_average_speed, ", sp, b" entries/sec\n") } else {
                cat!(b"            average speed:   ", sp, b" entries/sec\n") });
            if running {
                let (_, cu) = self.getvar("LastScanCurMsPerEntry");
                let cur = atof(&cu);
                let speed = if cur > 0.0 { (1000.0 / cur) * nb_threads as f64 } else { 0.0 };
                let sp = lamplighter_config::cvt::fmt_f64(b"%.2f\0", speed);
                out.write(&if csv { cat!(b"scan_current_speed, ", sp, b"\n") } else {
                    cat!(b"        >>> current speed:   ", sp, b" entries/sec\n") });
            }
        }
        if !csv {
            out.write(b"\n");
        }
        if lamplighter_listmgr::CHANGELOGS {
            let mut gaps = 16;
            let mut i = 0;
            while gaps > 0 {
                match self.display_changelog_stats(out, i, flags) {
                    Ok(()) => {}
                    Err(e) if e == -libc::ENOENT => gaps -= 1,
                    Err(_) => break,
                }
                i += 1;
            }
            if !csv {
                out.write(b"\n");
            }
        }
        match self.lmgr.get_var("MaxUsage") {
            Ok(v) => out.write(&if csv { cat!(b"usage_max, ", v, b"\n") } else { cat!(b"Storage unit usage max:   ", v, b"%\n") }),
            Err(DB_NOT_EXISTS) => out.write(if csv { &b"usage_max, not checked\n"[..] } else {
                b"Storage usage has never been checked\n" }),
            Err(_) => self.display(LVL_CRIT, b"ERROR retrieving variable MaxUsage from database"),
        }
        let names: Vec<Vec<u8>> = self.policies.map(|p| p.policy_list.iter().map(|p| p.name.clone()).collect()).unwrap_or_default();
        for n in names {
            self.display_policy_stats(out, &n, flags);
        }
    }

    /// report_deferred_rm
    pub fn report_deferred_rm(&mut self, out: &mut Out, flags: u32) {
        let list = [ATTR_INDEX_RM_TIME, lamplighter_tools::display::ATTR_INDEX_ID, ATTR_INDEX_TYPE, ATTR_INDEX_UID,
                    ATTR_INDEX_GID, ATTR_INDEX_SIZE, ATTR_INDEX_LAST_MOD, ATTR_INDEX_FULLPATH];
        let mut filter: Option<Filter> = None;
        if self.mk_global_filters(out, &mut filter, flags & NOHEADER == 0).is_err() {
            self.display(LVL_CRIT, b"ERROR: Failed to build filter");
            return;
        }
        let order = if flags & REVERSE != 0 { Sort::Desc } else { Sort::Asc };
        let numbers = self.numbers;
        let mut rm = match RmList::new(&mut self.lmgr, &self.schema, filter.as_mut(), Some((ATTR_INDEX_RM_TIME, order)), numbers) {
            Ok(r) => r,
            Err(_) => {
                self.display(LVL_CRIT, b"ERROR: Could not retrieve removed entries from database.");
                return;
            }
        };
        let csv = flags & CSV != 0;
        if flags & NOHEADER == 0 {
            self.disp().print_attr_list(out, false, &list, csv, None);
        }
        let (mut count, mut size) = (0u64, 0u64);
        while let Ok(Some((id, mut a))) = rm.next(&self.lmgr, &self.schema, numbers) {
            count += 1;
            if a.has(ATTR_INDEX_SIZE) {
                size = size.wrapping_add(a.size);
            }
            self.print_entry(out, 0, &list, &mut a, &id, csv, true, None);
        }
        if flags & NOHEADER == 0 {
            out.write(&cat!(format!("\nTotal: {count} entries, {size} bytes ("), format_file_size(size), b")\n"));
        }
    }

    /// maintenance_set (0: cancel)
    pub fn maintenance_set(&mut self, _flags: u32, when: i64) {
        if when == 0 {
            match self.lmgr.del_var("NextMaintenance") {
                Err(_) => self.display(LVL_CRIT, b"ERROR deleting variable NextMaintenance in database"),
                Ok(()) => self.display(LVL_EVENT, b"Next maintenance time has been cleared successfully"),
            }
            return;
        }
        match self.lmgr.set_var("NextMaintenance", when.to_string().as_bytes()) {
            Ok(()) => self.display(LVL_EVENT, b"Next maintenance time has been set successfully"),
            Err(_) => self.display(LVL_CRIT, b"ERROR setting variable NextMaintenance in database"),
        }
    }

    /// maintenance_get
    pub fn maintenance_get(&mut self, out: &mut Out, flags: u32) {
        let csv = flags & CSV != 0;
        match self.lmgr.get_var("NextMaintenance") {
            Ok(v) => {
                // the stored seconds, as a 64-bit number (C's atoi wrapped a
                // time after 2038 into 1963, "in the past"; fixed)
                let digits: Vec<u8> = v.iter().copied().skip_while(|c| c.is_ascii_whitespace())
                    .take_while(|c| c.is_ascii_digit()).collect();
                let ts = std::str::from_utf8(&digits).ok().and_then(|d| d.parse::<i64>().ok()).unwrap_or(0);
                let date = lamplighter_tools::display::date_str_signed(ts);
                // SAFETY: time(NULL)
                let now = unsafe { libc::time(std::ptr::null_mut()) as i64 };
                let past = if now >= ts { &b" (in the past: no effect)"[..] } else { b"" };
                out.write(&if csv { cat!(b"next_maintenance, ", date, past, b"\n") } else {
                    cat!(b"Next maintenance: ", date, past, b"\n") });
            }
            Err(DB_NOT_EXISTS) => out.write(if csv { &b"next_maintenance, none\n"[..] } else { b"No maintenance is planned\n" }),
            Err(_) => self.display(LVL_CRIT, b"ERROR retrieving variable NextMaintenance from database"),
        }
    }
}

/// Lustre 2.17's changelog record types (changelog_type2str, CL_LAST)
const CL_TYPES: [&str; 25] = ["MARK", "CREAT", "MKDIR", "HLINK", "SLINK", "MKNOD", "UNLNK", "RMDIR", "RENME", "RNMTO", "OPEN",
    "CLOSE", "LYOUT", "TRUNC", "SATTR", "XATTR", "HSM", "MTIME", "CTIME", "ATIME", "MIGRT", "FLRW", "RESYNC", "GXATR", "NOPEN"];

fn str2int(s: &[u8]) -> i32 {
    lamplighter_config::cvt::str2int(s)
}

/// str2bigint: sscanf("%lld%s") with no suffix allowed... as C reads it
fn str2bigint(s: &[u8]) -> i64 {
    let c = std::ffi::CString::new(lamplighter_config::cstr(s)).unwrap_or_default();
    let mut v: i64 = 0;
    let mut suffix = vec![0u8; s.len() + 1];
    // SAFETY: the suffix buffer is longer than the input.
    let n = unsafe {
        libc::sscanf(c.as_ptr(), b"%lld%s\0".as_ptr() as *const libc::c_char, &mut v as *mut i64,
                     suffix.as_mut_ptr() as *mut libc::c_char)
    };
    if n <= 0 || (n == 2 && suffix[0] != 0) {
        return -1;
    }
    v
}

fn atof(s: &[u8]) -> f64 {
    let c = std::ffi::CString::new(lamplighter_config::cstr(s)).unwrap_or_default();
    // SAFETY: a C string.
    unsafe { libc::atof(c.as_ptr()) }
}

/// FormatDuration (in lamplighter-config, which the engine shares)
pub(crate) use lamplighter_config::cvt::format_duration;
