// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/entry_processor/std_pipeline.c (the
// changelog records' parts), src/common/update_params.c (need_info_update)
// and src/common/rbh_misc.c (path_check_update) (Copyright (C) CEA/DAM,
// CeCILL-C).

//! The pipeline's handling of changelog records (stage 5c): what a record
//! means for the entry (GET_INFO_DB), what is read from the filesystem
//! (GET_INFO_FS), and the acknowledgement (CHGLOG_CLR).

use std::sync::Mutex;

use lamplighter_config::attrs::*;
use lamplighter_config::cat;
use lamplighter_config::logs::{LVL_CRIT, LVL_DEBUG, LVL_EVENT, LVL_FULL, LVL_MAJOR};
use lamplighter_config::modules::{UpdtItem, UPDT_ALWAYS, UPDT_NEVER, UPDT_ON_EVENT, UPDT_ON_EVENT_PERIODIC,
                                  UPDT_PERIODIC};
use lamplighter_listmgr::attrset::{stat2attrs, AttrSet};
use lamplighter_listmgr::fsinfo::EntryId;
use lamplighter_listmgr::lmgr::Lmgr;
use lamplighter_listmgr::matching;
use lamplighter_listmgr::rc::*;
use lamplighter_listmgr::schema::POSIX_ATTR_MASK;
use lamplighter_listmgr::{get, write};
use lamplighter_tools::lmgr_err2str;

use crate::chglog::*;
use crate::pipeline::{and_not, fs_or_db, unset, HasStd, Ctx, DbOp, Next, Op, STAGE_CHGLOG_CLR, STAGE_GET_INFO_DB,
                      STAGE_GET_INFO_FS, STAGE_PRE_APPLY};
use crate::status::{self, ProcAction};
use crate::now;

/// migrate_lock: one migrated entry moved at a time (a directory's move
/// and its child's touch the same NAMES rows through different indexes)
static MIGRATE_LOCK: Mutex<()> = Mutex::new(());

const fn m(i: u32) -> u32 {
    1 << i
}

/// obj_type_t clues: type2db
fn type_clue(t: u32) -> Option<&'static [u8]> {
    match t {
        CL_CREATE | CL_CLOSE | CL_TRUNC | CL_LAYOUT | CL_HSM => Some(b"file"),
        CL_MKDIR | CL_RMDIR => Some(b"dir"),
        CL_SOFTLINK => Some(b"symlink"),
        // (or another special type)
        CL_MKNOD => Some(b"chr"),
        _ => None,
    }
}

/// path_check_update's outcomes
#[derive(PartialEq, Eq)]
enum PathCheck {
    NoChange,
    Updated,
    Orphan,
}

fn lstat(path: &[u8]) -> Result<libc::stat, i32> {
    let c = std::ffi::CString::new(lamplighter_config::cstr(path)).map_err(|_| -libc::EINVAL)?;
    // SAFETY: a C string and our own buffer
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::lstat(c.as_ptr(), &mut st) != 0 {
            return Err(-std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
        }
        Ok(st)
    }
}

/// err_missing
fn err_missing(rc: i32) -> bool {
    rc.abs() == libc::ENOENT || rc.abs() == libc::ESTALE
}

impl<'a> Ctx<'a> {
    fn cl_display(&self, level: i32, msg: &[u8]) {
        lamplighter_config::logs::display(&self.log, level, crate::ENTRYPROC_TAG, msg);
    }

    /// attrs_for_status_mask(mask, fresh)
    fn attrs_for_status(&self, status: u32, fresh: bool) -> AttrMask {
        let mut out = AttrMask::NULL;
        for (i, smi) in self.schema.reg.instances.iter().enumerate() {
            if status & (1 << i) != 0 {
                out = out.or(if fresh { &smi.status_mask_fresh } else { &smi.status_mask_cached });
            }
        }
        out
    }

    /// name_status_mask
    fn name_status_mask(&self, status: u32) -> Vec<u8> {
        let mut out = Vec::new();
        for (i, smi) in self.schema.reg.instances.iter().enumerate() {
            if status & (1 << i) != 0 {
                if !out.is_empty() {
                    out.push(b',');
                }
                out.extend_from_slice(&smi.instance_name);
            }
        }
        out
    }

    /// need_info_update: whether the metadata (or the path) must be read
    /// again; `on_event`: whether an event may trigger it
    fn need_info_update(&self, attrs: &AttrSet, on_event: &mut bool, path: bool) -> bool {
        *on_event = false;
        let (pol, what, last): (UpdtItem, &str, Option<u32>) = if path {
            (self.updt.path, "POSIX path", attrs.has(ATTR_INDEX_PATH_UPDATE).then_some(attrs.path_update))
        } else {
            (self.updt.md, "metadata", attrs.has(ATTR_INDEX_MD_UPDATE).then_some(attrs.md_update))
        };
        let t = now();
        let (do_update, why) = match last {
            None => (true, "not in DB/never updated"),
            Some(_) if attrs.has(ATTR_INDEX_FULLPATH) && attrs.fullpath.first() != Some(&b'/') =>
                (true, "partial path in DB"),
            Some(last) => match pol.when {
                UPDT_ALWAYS => (true, "policy is 'always update'"),
                UPDT_NEVER => (false, ""),
                UPDT_ON_EVENT => {
                    *on_event = true;
                    (false, "")
                }
                UPDT_PERIODIC => {
                    if t - last as i64 >= pol.period_max as i64 { (true, "expired") } else { (false, "") }
                }
                UPDT_ON_EVENT_PERIODIC => {
                    if t - (last as i64) < pol.period_min as i64 {
                        (false, "")
                    } else if t - last as i64 >= pol.period_max as i64 {
                        (true, "expired")
                    } else {
                        *on_event = true;
                        (false, "")
                    }
                }
                other => {
                    lamplighter_config::logs::display(&self.log, LVL_CRIT, "UpdtParams",
                        format!("Unknown update policy {other:#x}").as_bytes());
                    // (C returned -1 from this bool function: true)
                    return true;
                }
            },
        };
        if do_update {
            lamplighter_config::logs::display(&self.log, LVL_FULL, "UpdtParams", format!("Update of {what}: \
                reason={why}, last_update={}", last.unwrap_or(0)).as_bytes());
        }
        do_update
    }

    /// check_path_info: a warning if parent and name are missing
    fn check_path_info(&self, op: &mut Op, recname: &str) {
        if !op.fs_attrs.has(ATTR_INDEX_PARENT_ID) || !op.fs_attrs.has(ATTR_INDEX_NAME) {
            self.cl_display(LVL_MAJOR, format!("WARNING: name and parent should be set by {recname} record").as_bytes());
            op.fs_attr_need.set_index(ATTR_INDEX_NAME);
            op.fs_attr_need.set_index(ATTR_INDEX_PARENT_ID);
        }
    }

    fn rec(op: &Op) -> ClRec {
        op.cl.as_ref().expect("a changelog operation").rec.clone()
    }

    /// logrec2dbneed: what to read from the database for this record
    fn logrec2dbneed(&self, op: &mut Op) {
        let rec = Self::rec(op);
        let clue = type_clue(rec.type_);
        op.db_attr_need = AttrMask::NULL;
        match clue {
            None => op.db_attr_need.set_index(ATTR_INDEX_TYPE),
            Some(t) => {
                op.fs_attrs.mask.set_index(ATTR_INDEX_TYPE);
                op.fs_attrs.type_ = t.to_vec();
            }
        }
        // (diff_mask: lamplighter-diff's, empty for the daemon)
        let check_if_last = op.cl.as_ref().is_some_and(|c| c.check_if_last_entry);
        if rec.type_ == CL_UNLINK && check_if_last {
            op.db_attr_need.set_index(ATTR_INDEX_NLINK);
        } else if rec.type_ == CL_HARDLINK {
            op.db_attr_need.set_index(ATTR_INDEX_NLINK);
        }
        // a last unlink: the soft removal filters' attributes only
        if rec.type_ == CL_UNLINK && rec.flags & CLF_UNLINK_LAST != 0 {
            op.db_attr_need = op.db_attr_need.or(&status::softrm_mask(self.schema.reg));
            return;
        }
        if self.updt.md.when != UPDT_ALWAYS {
            op.db_attr_need.set_index(ATTR_INDEX_MD_UPDATE);
        }
        if self.updt.path.when != UPDT_ALWAYS && rec.namelen == 0 {
            op.db_attr_need.set_index(ATTR_INDEX_PATH_UPDATE);
        }
        if lamplighter_config::reload::setting::detect_fake_mtime(self.ep.detect_fake_mtime) {
            op.db_attr_need.set_index(ATTR_INDEX_CREATION_TIME);
        }
        if clue.is_none() || clue == Some(b"symlink") {
            op.db_attr_need.set_index(ATTR_INDEX_LINK);
        }
        if lamplighter_config::reload::setting::match_classes(self.match_classes) {
            if lamplighter_config::reload::setting::fileclass_when(self.updt.fileclass.when) != UPDT_ALWAYS {
                op.db_attr_need.set_index(ATTR_INDEX_CLASS_UPDATE);
            }
            let tmp = and_not(&self.pols.global_fileset_mask, &op.fs_attrs.mask);
            op.db_attr_need = op.db_attr_need.or(&tmp);
        }
        let mut scope = 0u32;
        let id = op.entry_id.unwrap_or_default();
        matching::add_matching_scopes_mask(&self.log, self.schema, self.pols, &self.fs_path, self.numbers, &id,
            &op.fs_attrs, true, &mut scope);
        let tmp = and_not(&self.attrs_for_status(scope, false), &op.fs_attrs.mask);
        op.db_attr_need = op.db_attr_need.or(&tmp);
        // a rename: match the new name, not the database's
        if rec.type_ == CL_EXT && op.db_attr_need.has_std(ATTR_INDEX_FULLPATH) {
            let (rc, path) = lamplighter_listmgr::lustre::full_path(&self.log, &self.fs.mount_point, &id);
            if rc == 0 {
                op.fs_attrs.mask.set_index(ATTR_INDEX_FULLPATH);
                op.fs_attrs.fullpath = path;
                unset(&mut op.db_attr_need, ATTR_INDEX_FULLPATH);
            }
        }
    }

    /// The record's GET_INFO_DB (EntryProc_get_info_db, changelog part)
    pub(crate) fn get_info_db_cl(&self, lmgr: &mut Lmgr, op: &mut Op) -> Next {
        let rec = Self::rec(op);
        // an UNLINK the reader made for a rename's target, on an MDS that
        // does not give its FID: from the database, by parent and name
        if rec.type_ == CL_UNLINK && op.cl.as_ref().is_some_and(|c| c.get_fid_from_db) {
            if let Some(c) = op.cl.as_mut() {
                c.get_fid_from_db = false;
            }
            let name = if op.fs_attrs.has(ATTR_INDEX_NAME) { op.fs_attrs.name.clone() } else { rec.name().to_vec() };
            // (EntryProcessor_Unblock, and the id registered first: done by
            // the entry processor when the stage returns)
            op.unblock = true;
            match get::get_fid_from_path(lmgr, &rec.pfid, &name) {
                Ok(id) => {
                    if !fid_is_sane(&rec.pfid) {
                        self.cl_display(LVL_MAJOR, format!("Error: insane parent fid {} from DB", rec.pfid.to_str())
                            .as_bytes());
                    }
                    op.entry_id = Some(id);
                }
                Err(_) => {
                    self.cl_display(LVL_FULL, b"Warning: parent/filename for UNLINK not found");
                    return Next::Remove;
                }
            }
        }
        let id = op.entry_id.unwrap_or_default();
        // an entry migrated to another MDT: the database moves it to its new
        // FID; its name and parent come from the filesystem
        if rec.type_ == CL_MIGRATE {
            if rec.flags & CLF_RENAME != 0 && fid_is_sane(&rec.sfid) && rec.sfid != id {
                let r = {
                    let _g = MIGRATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                    write::change_id(lmgr, &rec.sfid, &id)
                };
                match r {
                    Err(rc) => self.cl_display(LVL_CRIT, format!("Error {rc} moving migrated entry {} to its new FID \
                        {}: {}", rec.sfid.to_str(), id.to_str(), lmgr_err2str(rc)).as_bytes()),
                    Ok(()) => self.cl_display(LVL_DEBUG, format!("Migrated entry {} has new FID {}", rec.sfid.to_str(),
                        id.to_str()).as_bytes()),
                }
            }
            op.fs_attr_need.set_index(ATTR_INDEX_NAME);
            op.fs_attr_need.set_index(ATTR_INDEX_PARENT_ID);
        }
        self.logrec2dbneed(op);
        op.db_attrs = AttrSet { mask: op.db_attr_need, ..AttrSet::default() };
        match get::get(lmgr, self.schema, &id, &mut op.db_attrs, self.numbers) {
            Ok(()) => op.db_exists = true,
            Err(DB_NOT_EXISTS) => {
                op.db_exists = false;
                op.db_attrs.mask = AttrMask::NULL;
            }
            Err(rc) => {
                self.cl_display(LVL_CRIT, format!("Error {rc} retrieving entry {} from DB: {}.", id.to_str(),
                    lmgr_err2str(rc)).as_bytes());
                op.db_exists = false;
                op.db_attrs.mask = AttrMask::NULL;
            }
        }
        let next = self.process_log_rec(op);
        // after the record: it may ask for statuses
        let tmp = self.attrs_for_status(op.fs_attr_need.status, true);
        op.fs_attr_need = op.fs_attr_need.or(&tmp);
        let rec = Self::rec(op);
        let need = &op.fs_attr_need;
        let b = |x: bool| x as u32;
        let name: &[u8] = if rec.namelen != 0 { rec.name() } else { b"<null>" };
        self.cl_display(LVL_DEBUG, &cat!(format!("RECORD: {} {} {} ", type2str(rec.type_), id.to_str(),
            alt_hex((rec.flags & CLF_FLAGMASK) as u64)).as_bytes(), name, format!(" => getstripe={}, getattr={}, getpath={}, \
            readlink={}, getstatus(", b(need.has_std(ATTR_INDEX_STRIPE_INFO) || need.has_std(ATTR_INDEX_STRIPE_ITEMS)),
            b(need.std & POSIX_ATTR_MASK != 0),
            b(need.std & (m(ATTR_INDEX_FULLPATH) | m(ATTR_INDEX_NAME) | m(ATTR_INDEX_PARENT_ID) | m(ATTR_INDEX_DEPTH))
                != 0),
            b(need.has_std(ATTR_INDEX_LINK))).as_bytes(), self.name_status_mask(need.status), b")"));
        self.check_fullpath(op);
        next
    }

    /// EntryProc_ProcessLogRec: the database operation a record means, or
    /// what must be read first
    fn process_log_rec(&self, op: &mut Op) -> Next {
        let mut rec = Self::rec(op);
        let id = op.entry_id.unwrap_or_default();
        let deletion = self.pols.manage_deleted;
        let mut md_allow_event_updt = true;
        if rec.type_ == CL_UNLINK {
            let yn = |b: bool| if b { "yes" } else { "no" };
            let known = if op.db_exists { "known" } else { "unknown" };
            if cfg!(feature = "lhsm") {
                self.cl_display(LVL_DEBUG, format!("UNLINK on {known} entry {}: last={}, archived={}", id.to_str(),
                    yn(rec.flags & CLF_UNLINK_LAST != 0), yn(rec.flags & CLF_UNLINK_HSM_EXISTS != 0)).as_bytes());
            } else {
                self.cl_display(LVL_DEBUG, format!("UNLINK on {known} entry {}: last={}", id.to_str(),
                    yn(rec.flags & CLF_UNLINK_LAST != 0)).as_bytes());
            }
            let check_if_last = op.cl.as_ref().is_some_and(|c| c.check_if_last_entry);
            if !deletion && check_if_last && op.db_attrs.has(ATTR_INDEX_NLINK) && op.db_attrs.nlink <= 1 {
                self.cl_display(LVL_DEBUG, format!("UNLINK record for entry with nlink={} in DB => removing it",
                    op.db_attrs.nlink).as_bytes());
                rec.flags |= CLF_UNLINK_LAST;
                if let Some(c) = op.cl.as_mut() {
                    c.rec.flags |= CLF_UNLINK_LAST;
                }
            }
            if rec.flags & CLF_UNLINK_LAST != 0 {
                if !deletion {
                    if op.db_exists {
                        op.db_op = Some(DbOp::RemoveLast);
                        return Next::Stage(STAGE_PRE_APPLY);
                    }
                    return Next::Stage(STAGE_CHGLOG_CLR);
                }
                // the policies' cases: in the changelog callbacks
            } else if op.db_exists {
                // other names remain: remove this one only
                op.db_op = Some(DbOp::RemoveOne);
                return Next::Stage(STAGE_PRE_APPLY);
            } else {
                return Next::Stage(STAGE_CHGLOG_CLR);
            }
        } else if rec.type_ == CL_RENAME {
            // the source name: removed
            op.db_op = Some(DbOp::RemoveOne);
            return Next::Stage(STAGE_PRE_APPLY);
        } else if rec.type_ == CL_RMDIR {
            if op.db_exists {
                op.db_op = Some(DbOp::RemoveLast);
                return Next::Stage(STAGE_PRE_APPLY);
            }
            return Next::Stage(STAGE_CHGLOG_CLR);
        }
        if rec.type_ != CL_UNLINK && rec.type_ != CL_RMDIR {
            if !op.db_exists {
                self.cl_display(LVL_FULL, format!("{}not in DB: INSERT", id.to_str()).as_bytes());
                op.db_op = Some(DbOp::Insert);
                op.fs_attrs.mask.set_index(ATTR_INDEX_CREATION_TIME);
                op.fs_attrs.creation_time = cltime2sec(rec.time);
                let tmp = AttrMask::std(POSIX_ATTR_MASK | m(ATTR_INDEX_NAME) | m(ATTR_INDEX_PARENT_ID)
                    | m(ATTR_INDEX_STRIPE_INFO) | m(ATTR_INDEX_STRIPE_ITEMS) | m(ATTR_INDEX_LINK) | m(ATTR_INDEX_PROJID));
                let tmp = and_not(&tmp, &op.fs_attrs.mask);
                op.fs_attr_need = op.fs_attr_need.or(&tmp);
                if op.db_attr_need.has_std(ATTR_INDEX_FULLPATH) && !op.fs_attrs.has(ATTR_INDEX_FULLPATH) {
                    op.fs_attr_need.set_index(ATTR_INDEX_FULLPATH);
                }
            } else {
                op.db_op = Some(DbOp::Update);
                let db_missing = and_not(&op.db_attr_need, &op.db_attrs.mask);
                if db_missing.std & POSIX_ATTR_MASK != 0 && op.fs_attrs.mask.std & POSIX_ATTR_MASK != POSIX_ATTR_MASK {
                    op.fs_attr_need.std |= POSIX_ATTR_MASK;
                }
                let ty = fs_or_db(op, ATTR_INDEX_TYPE).map(|a| a.type_.clone());
                // the project id if missing (files and directories). (C
                // tested "file AND dir", never true: it only asked when the
                // type was unknown.)
                if db_missing.has_std(ATTR_INDEX_PROJID) && !op.fs_attrs.has(ATTR_INDEX_PROJID)
                    && ty.as_deref().map_or(true, |t| t == b"file" || t == b"dir") {
                    op.fs_attr_need.set_index(ATTR_INDEX_PROJID);
                }
                if db_missing.has_std(ATTR_INDEX_STRIPE_INFO) && !op.fs_attrs.has(ATTR_INDEX_STRIPE_INFO)
                    && ty.as_deref().map_or(true, |t| t == b"file") {
                    op.fs_attr_need.set_index(ATTR_INDEX_STRIPE_INFO);
                    op.fs_attr_need.set_index(ATTR_INDEX_STRIPE_ITEMS);
                }
                if db_missing.has_std(ATTR_INDEX_LINK) && !op.fs_attrs.has(ATTR_INDEX_LINK)
                    && ty.as_deref().map_or(true, |t| t == b"symlink") {
                    op.fs_attr_need.set_index(ATTR_INDEX_LINK);
                }
                let db = op.db_attrs.clone();
                if self.need_info_update(&db, &mut md_allow_event_updt, false) {
                    op.fs_attr_need.std |= POSIX_ATTR_MASK;
                }
                let mut ignored = false;
                if (!op.fs_attrs.has(ATTR_INDEX_PARENT_ID) || !op.fs_attrs.has(ATTR_INDEX_NAME))
                    && (self.need_info_update(&db, &mut ignored, true)
                        || db_missing.std & (m(ATTR_INDEX_FULLPATH) | m(ATTR_INDEX_NAME) | m(ATTR_INDEX_PARENT_ID)) != 0) {
                    op.fs_attr_need.std |= m(ATTR_INDEX_NAME) | m(ATTR_INDEX_PARENT_ID);
                }
            }
        }
        self.fill_from_log_rec(op, md_allow_event_updt)
    }

    /// EntryProc_FillFromLogRec: what the record tells about the entry
    fn fill_from_log_rec(&self, op: &mut Op, allow_md_updt: bool) -> Next {
        let rec = Self::rec(op);
        let id = op.entry_id.unwrap_or_default();
        let mut cl_cb_status_mask = 0u32;
        let mut status_mask_set = false;
        let scopes = |op: &Op, mask: &mut u32| {
            matching::add_matching_scopes_mask(&self.log, self.schema, self.pols, &self.fs_path, self.numbers, &id,
                &op.fs_attrs, true, mask);
        };
        let refresh = POSIX_ATTR_MASK | m(ATTR_INDEX_STRIPE_INFO) | m(ATTR_INDEX_PROJID);
        match rec.type_ {
            CL_CREATE => {
                unset(&mut op.fs_attr_need, ATTR_INDEX_LINK);
                self.check_path_info(op, "CREATE");
                // already known: a previous filesystem, reformatted (or a
                // scan): a full update
                if op.db_exists {
                    let shown: Vec<u8> = if op.db_attrs.has(ATTR_INDEX_FULLPATH) {
                        cat!(b", path=", op.db_attrs.fullpath)
                    } else if op.db_attrs.has(ATTR_INDEX_NAME) {
                        cat!(b", name=", op.db_attrs.name)
                    } else {
                        Vec::new()
                    };
                    self.cl_display(LVL_EVENT, &cat!(format!("CREATE record on already existing entry {}", id.to_str())
                        .as_bytes(), shown, b". This is normal if you scanned it previously."));
                    op.fs_attrs.mask.set_index(ATTR_INDEX_CREATION_TIME);
                    op.fs_attrs.creation_time = cltime2sec(rec.time);
                    op.fs_attr_need.std |= refresh;
                    let mut st = op.fs_attr_need.status;
                    scopes(op, &mut st);
                    op.fs_attr_need.status = st;
                    cl_cb_status_mask = op.fs_attr_need.status;
                    status_mask_set = true;
                }
            }
            CL_MIGRATE => {
                // moved with what the database knew: refresh the attributes
                // and the statuses, as for a CREATE of a known entry
                op.fs_attr_need.std |= refresh;
                let mut st = op.fs_attr_need.status;
                scopes(op, &mut st);
                op.fs_attr_need.status = st;
                cl_cb_status_mask = op.fs_attr_need.status;
                status_mask_set = true;
            }
            CL_HARDLINK => self.check_path_info(op, "HARDLINK"),
            CL_MKDIR | CL_RMDIR => {
                op.fs_attrs.mask.set_index(ATTR_INDEX_TYPE);
                op.fs_attrs.type_ = b"dir".to_vec();
                unset(&mut op.fs_attr_need, ATTR_INDEX_LINK);
                unset(&mut op.fs_attr_need, ATTR_INDEX_STRIPE_INFO);
                unset(&mut op.fs_attr_need, ATTR_INDEX_STRIPE_ITEMS);
                op.fs_attrs.mask.set_index(ATTR_INDEX_DIRCOUNT);
                op.fs_attrs.dircount = 0;
                self.check_path_info(op, type2str(rec.type_));
            }
            CL_SOFTLINK => {
                op.fs_attrs.mask.set_index(ATTR_INDEX_TYPE);
                op.fs_attrs.type_ = b"symlink".to_vec();
                op.fs_attr_need.set_index(ATTR_INDEX_LINK);
                unset(&mut op.fs_attr_need, ATTR_INDEX_STRIPE_INFO);
                unset(&mut op.fs_attr_need, ATTR_INDEX_STRIPE_ITEMS);
            }
            CL_HSM if cfg!(feature = "lhsm") => unset(&mut op.fs_attr_need, ATTR_INDEX_LINK),
            CL_UNLINK => self.check_path_info(op, "UNLINK"),
            CL_LAYOUT => {
                op.fs_attr_need.set_index(ATTR_INDEX_STRIPE_INFO);
                op.fs_attr_need.set_index(ATTR_INDEX_STRIPE_ITEMS);
            }
            CL_SETATTR if cfg!(feature = "lustre") => op.fs_attr_need.set_index(ATTR_INDEX_PROJID),
            _ => {}
        }
        if op.db_exists {
            if rec.type_ == CL_EXT {
                self.check_path_info(op, "RENAME");
            }
            if allow_md_updt && matches!(rec.type_, CL_MTIME | CL_CTIME | CL_CLOSE | CL_TRUNC | CL_HSM | CL_SETATTR) {
                self.cl_display(LVL_DEBUG, format!("Getattr needed because this is a {} event, and metadata has not \
                    been recently updated.", type2str(rec.type_)).as_bytes());
                op.fs_attr_need.std |= POSIX_ATTR_MASK;
            }
        }
        if !status_mask_set {
            // not the database's cached statuses: they may be outdated
            scopes(op, &mut cl_cb_status_mask);
        } else {
            cl_cb_status_mask = op.fs_attr_need.status;
        }
        let mut status_need = 0u32;
        let mut action = ProcAction::None;
        let live = lamplighter_config::reload::sm_configs();
        let cfgs = live.as_deref().unwrap_or(&self.sm_cfgs);
        let path = self.fs.fid_path(&id);
        let db = op.db_attrs.clone();
        status::run_all_cl_cb(&self.log, self.schema.reg, cfgs, &rec, &id, &path, &db, &mut op.fs_attrs,
            &mut status_need, cl_cb_status_mask, &mut action);
        op.fs_attr_need.status |= status_need;
        let deletion = self.pols.manage_deleted;
        match action {
            ProcAction::None => {
                self.cl_display(LVL_DEBUG, format!("{}: run_all_cl_cb=none", id.to_str()).as_bytes());
            }
            ProcAction::RmAll => {
                self.cl_display(LVL_DEBUG, format!("{}: run_all_cl_cb=rm from DB", id.to_str()).as_bytes());
                if op.db_exists {
                    op.db_op = Some(DbOp::RemoveLast);
                    return Next::Stage(STAGE_PRE_APPLY);
                }
                return Next::Stage(STAGE_CHGLOG_CLR);
            }
            ProcAction::SoftrmIfExists => {
                self.cl_display(LVL_DEBUG, format!("{}: run_all_cl_cb=softrm if exists in DB", id.to_str()).as_bytes());
                if !deletion {
                    op.db_op = Some(DbOp::RemoveLast);
                    return Next::Stage(STAGE_PRE_APPLY);
                } else if op.db_exists {
                    op.db_op = Some(DbOp::SoftRemove);
                    return Next::Stage(STAGE_PRE_APPLY);
                }
                return Next::Stage(STAGE_CHGLOG_CLR);
            }
            ProcAction::SoftrmAlways => {
                self.cl_display(LVL_DEBUG, format!("{}: run_all_cl_cb=always softrm", id.to_str()).as_bytes());
                op.db_op = Some(if deletion { DbOp::SoftRemove } else { DbOp::RemoveLast });
                return Next::Stage(STAGE_PRE_APPLY);
            }
        }
        Next::Stage(STAGE_GET_INFO_FS)
    }

    /// rm_record: what to do with an entry that is gone from the
    /// filesystem
    fn rm_record(&self, op: &mut Op) -> Next {
        if !op.db_exists && !self.pols.manage_deleted {
            return self.skip_record(op);
        }
        if let Some(c) = op.cl.as_ref() {
            if c.rec.type_ != CL_UNLINK && c.rec.type_ != CL_RMDIR {
                // lstat by FID failed: an UNLINK record will remove it
                return self.skip_record(op);
            }
        }
        let id = op.entry_id.unwrap_or_default();
        let mut merged = AttrSet::default();
        lamplighter_listmgr::attrset::merge(self.schema, &mut merged, &op.fs_attrs, true);
        lamplighter_listmgr::attrset::merge(self.schema, &mut merged, &op.db_attrs, false);
        match status::match_all_softrm_filters(&self.log, self.schema.reg, &id, &merged) {
            ProcAction::None => {
                self.cl_display(LVL_DEBUG, format!("{}: match_all_softrm_filters=none", id.to_str()).as_bytes());
            }
            ProcAction::RmAll => {
                self.cl_display(LVL_DEBUG, format!("{}: match_all_softrm_filters=rm from DB", id.to_str()).as_bytes());
                // (C called rm_record again here: the filters gave the same
                // answer, and it recursed until the stack ran out. Removed
                // from the database, as the answer says.)
                if !op.db_exists {
                    return self.skip_record(op);
                }
                op.db_op = Some(DbOp::RemoveLast);
            }
            ProcAction::SoftrmIfExists => {
                self.cl_display(LVL_DEBUG, format!("{}: match_all_softrm_filters=softrm if exists in DB (exist={})",
                    id.to_str(), op.db_exists as i32).as_bytes());
                if !op.db_exists {
                    return self.skip_record(op);
                }
                op.db_op = Some(DbOp::SoftRemove);
            }
            ProcAction::SoftrmAlways => {
                self.cl_display(LVL_DEBUG, format!("{}: match_all_softrm_filters=always softrm", id.to_str()).as_bytes());
                op.db_op = Some(DbOp::SoftRemove);
            }
        }
        Next::Stage(STAGE_PRE_APPLY)
    }

    /// path_check_update: the parent and name from the link EA, the
    /// full path by FID
    fn path_check_update(&self, id: &EntryId, fid_path: &[u8], a: &mut AttrSet, need: &AttrMask) -> PathCheck {
        let mut updated = false;
        if need.std & (m(ATTR_INDEX_NAME) | m(ATTR_INDEX_PARENT_ID)) != 0 {
            match lamplighter_listmgr::lustre::name_parent(&self.log, fid_path, 0, 256) {
                Ok((mut parent, name)) => {
                    // in a striped directory, the link EA names the stripe
                    // object: the database knows the directory's master FID
                    if let Ok(master) = lamplighter_listmgr::lustre::master_fid(&self.log, &self.fs.mount_point,
                                                                               &parent) {
                        parent = master;
                    }
                    a.parent_id = parent;
                    a.name = name;
                    a.mask.set_index(ATTR_INDEX_NAME);
                    a.mask.set_index(ATTR_INDEX_PARENT_ID);
                    a.mask.set_index(ATTR_INDEX_PATH_UPDATE);
                    a.path_update = now() as u32;
                    updated = true;
                }
                Err(rc) if rc == -libc::ENODATA => {
                    lamplighter_config::logs::display(&self.log, LVL_DEBUG, "PatchCheck", format!("Entry {} has no \
                        path. It is likely a volatile", id.to_str()).as_bytes());
                    return PathCheck::Orphan;
                }
                Err(rc) if rc != -libc::ENOENT => {
                    lamplighter_config::logs::display(&self.log, LVL_MAJOR, "PathCheck", format!("Failed to get \
                        parent+name for {}: {}", id.to_str(), crate::strerror(-rc)).as_bytes());
                }
                Err(_) => {}
            }
        }
        if need.has_std(ATTR_INDEX_FULLPATH) {
            let (rc, path) = lamplighter_listmgr::lustre::full_path(&self.log, &self.fs.mount_point, id);
            if rc == 0 {
                a.fullpath = path;
                a.mask.set_index(ATTR_INDEX_FULLPATH);
                updated = true;
            } else if rc != -libc::ENOENT {
                lamplighter_config::logs::display(&self.log, LVL_MAJOR, "PathCheck", format!("Failed to retrieve \
                    fullpath for {}: {}", id.to_str(), crate::strerror(-rc)).as_bytes());
            }
        }
        if updated { PathCheck::Updated } else { PathCheck::NoChange }
    }

    /// GET_INFO_FS's changelog parts: the attributes of a record's entry
    /// (by FID), and its path; Some(next) when the operation goes
    /// elsewhere
    pub(crate) fn get_info_fs_cl(&self, op: &mut Op, path: &[u8]) -> Option<Next> {
        let id = op.entry_id.unwrap_or_default();
        if op.fs_attr_need.std & POSIX_ATTR_MASK != 0 && op.cl.is_some() {
            match lstat(path) {
                Err(rc) if err_missing(rc) => {
                    self.cl_display(LVL_DEBUG, &cat!(b"Entry ", path, b" no longer exists"));
                    return Some(self.rm_record(op));
                }
                Err(rc) => {
                    self.cl_display(LVL_DEBUG, &cat!(b"lstat() failed on ", path, b": ",
                        crate::strerror(-rc).as_bytes()));
                    return Some(self.skip_record(op));
                }
                Ok(st) if st.st_nlink == 0 => {
                    self.cl_display(LVL_DEBUG, &cat!(b"Entry ", path, b" has nlink=0: remove pending"));
                    return Some(self.rm_record(op));
                }
                Ok(st) => {
                    stat2attrs(&st, &mut op.fs_attrs, self.numbers,
                        lamplighter_config::reload::setting::last_access_only_atime(self.last_access_only_atime));
                    op.fs_attrs.mask.set_index(ATTR_INDEX_MD_UPDATE);
                    op.fs_attrs.md_update = now() as u32;
                }
            }
        }
        let need = op.fs_attr_need;
        if need.std & (m(ATTR_INDEX_FULLPATH) | m(ATTR_INDEX_NAME) | m(ATTR_INDEX_PARENT_ID) | m(ATTR_INDEX_DEPTH)) != 0
            && self.path_check_update(&id, path, &mut op.fs_attrs, &need) == PathCheck::Orphan {
            // not in the namespace
            return Some(self.skip_record(op));
        }
        None
    }

    /// EntryProc_chglog_clr: the record is in the database: acknowledge it
    pub(crate) fn chglog_clr(&self, lmgr: &mut Lmgr, op: &mut Op) {
        let Some(cl) = op.cl.as_ref() else { return };
        self.cl_display(LVL_FULL, format!("stage STAGE_CHGLOG_CLR - record #{} - id={}", cl.rec.index,
            op.entry_id.unwrap_or_default().to_str()).as_bytes());
        let rc = cl.reader.record_committed(lmgr, &cl.rec);
        if rc != 0 {
            self.cl_display(LVL_CRIT, format!("Error {rc} performing callback at stage STAGE_CHGLOG_CLR.").as_bytes());
        }
    }
}

// (used by the dispatch: keep the stage constants referenced)
const _: usize = STAGE_GET_INFO_DB + STAGE_GET_INFO_FS;
