// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/entry_processor/std_pipeline.c (the
// stages a scanned entry goes through) and entry_proc_impl.c (batching
// and the statistics) (Copyright (C) CEA/DAM, CeCILL-C).

//! The standard pipeline, for scans: GET_INFO_DB, GET_INFO_FS,
//! PRE_APPLY, DB_APPLY (batched), and RM_OLD_ENTRIES at the end of a
//! scan. One thread runs an operation through its stages at once; the
//! database result is C's, whatever the threads did there.

use lamplighter_config::attrs::*;
use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_DEBUG, LVL_EVENT, LVL_FULL, LVL_MAJOR, LVL_VERB};
use lamplighter_config::modules::{UpdtParams, UPDT_ALWAYS};
use lamplighter_config::policies::Policies;
use lamplighter_config::scancfg::EntryProcConfig;
use lamplighter_listmgr::attrset::{merge, what_diff, AttrSet};
use lamplighter_listmgr::filter::{Cmp, FValue, Filter};
use lamplighter_listmgr::fsinfo::EntryId;
use lamplighter_listmgr::lmgr::{Lmgr, OPIDX_GET, OPIDX_INSERT, OPIDX_RM, OPIDX_UPDATE};
use lamplighter_listmgr::matching;
use lamplighter_listmgr::rc::*;
use lamplighter_listmgr::schema::{is_read_only_field, Schema};
use lamplighter_listmgr::{get, remove, write};
use lamplighter_tools::lmgr_err2str;

use crate::{now, ENTRYPROC_TAG};

/// The stages of a POSIX build's standard pipeline
pub const STAGE_GET_FID: usize = 0;
pub const STAGE_GET_INFO_DB: usize = 1;
pub const STAGE_GET_INFO_FS: usize = 2;
pub const STAGE_PRE_APPLY: usize = 3;
pub const STAGE_DB_APPLY: usize = 4;
pub const STAGE_RM_OLD_ENTRIES: usize = 5;

/// db_op_type
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DbOp {
    None,
    Insert,
    Update,
}

/// The end-of-scan operation (RM_OLD_ENTRIES)
#[derive(Clone, Debug)]
pub struct GcOp {
    pub gc_entries: bool,
    pub gc_names: bool,
    /// fs_attrs: md_update (the scan's start), fullpath (a partial scan's root)
    pub attrs: AttrSet,
    /// the callback's parameter, as C logs it
    pub what: &'static str,
}

/// entry_proc_op_t, for scanned entries
#[derive(Clone, Debug, Default)]
pub struct Op {
    pub entry_id: Option<EntryId>,
    pub fs_attrs: AttrSet,
    pub db_attrs: AttrSet,
    pub db_attr_need: AttrMask,
    pub fs_attr_need: AttrMask,
    pub db_exists: bool,
    pub db_op: Option<DbOp>,
}

/// A stage's statistics (list_by_stage_t)
#[derive(Clone, Copy, Debug, Default)]
struct StageStats {
    total_processed: u64,
    nb_batches: u64,
    total_batched: u64,
    time: std::time::Duration,
}

fn and_not(a: &AttrMask, b: &AttrMask) -> AttrMask {
    AttrMask { std: a.std & !b.std, status: a.status & !b.status, sm_info: a.sm_info & !b.sm_info }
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

fn is_null(m: &AttrMask) -> bool {
    m.std == 0 && m.status == 0 && m.sm_info == 0
}

/// ATTR_FSorDB: the attribute from the filesystem, or else the database
fn fs_or_db(op: &Op, i: u32) -> Option<&AttrSet> {
    if op.fs_attrs.has(i) {
        Some(&op.fs_attrs)
    } else if op.db_attrs.has(i) {
        Some(&op.db_attrs)
    } else {
        None
    }
}

/// The pipeline, and what its stages read.
pub struct Pipeline<'a> {
    pub log: LogState,
    pub schema: &'a Schema<'a>,
    pub pols: &'a Policies,
    pub updt: &'a UpdtParams,
    pub ep: &'a EntryProcConfig,
    pub fs_path: Vec<u8>,
    pub root_id: EntryId,
    pub numbers: bool,
    /// the workers' list manager session
    pub lmgr: Lmgr,
    /// the status manager instances' configurations (by instance)
    pub sm_cfgs: Vec<lamplighter_config::smcfg::SmConfig>,
    stats: Vec<StageStats>,
    /// DB_APPLY operations waiting to be applied together
    batch: Vec<Op>,
    batch_mask: AttrMask,
}

impl<'a> Pipeline<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(log: LogState, schema: &'a Schema<'a>, pols: &'a Policies, updt: &'a UpdtParams, ep: &'a EntryProcConfig,
               fs_path: Vec<u8>, root_id: EntryId, numbers: bool, lmgr: Lmgr) -> Pipeline<'a> {
        Pipeline { log, schema, pols, updt, ep, fs_path, root_id, numbers, lmgr, sm_cfgs: Vec::new(),
                   stats: vec![StageStats::default(); ep.pipeline.len()], batch: Vec::new(), batch_mask: AttrMask::NULL }
    }

    fn display(&self, level: i32, msg: &[u8]) {
        logs::display(&self.log, level, ENTRYPROC_TAG, msg);
    }

    fn count(&mut self, stage: usize, n: u64, t: std::time::Duration) {
        let s = &mut self.stats[stage];
        s.total_processed += n;
        if n > 1 {
            s.nb_batches += 1;
            s.total_batched += n;
        }
        s.time += t;
    }

    /// all_status_mask
    fn all_status_mask(&self) -> u32 {
        let n = self.schema.reg.instances.len() as u32;
        if n >= 32 { u32::MAX } else { (1u32 << n) - 1 }
    }

    /// attrs_for_status_mask(mask, fresh=false)
    fn attrs_for_status_mask(&self, status: u32) -> AttrMask {
        let mut out = AttrMask::NULL;
        for (i, smi) in self.schema.reg.instances.iter().enumerate() {
            if status & (1 << i) != 0 {
                out = out.or(&smi.status_mask_cached);
            }
        }
        out
    }

    /// EntryProcessor_Push: run a scanned entry through the stages.
    pub fn push(&mut self, mut op: Op) {
        // the id constraint (STAGE_FLAG_ID_CONSTRAINT at GET_INFO_DB): an
        // operation waits until those on the same entry are applied (a hard
        // link's second name is then an update)
        if op.entry_id.is_some() && self.batch.iter().any(|b| b.entry_id == op.entry_id) {
            self.flush();
        }
        let t = std::time::Instant::now();
        let keep = self.get_info_db(&mut op);
        self.count(STAGE_GET_INFO_DB, 1, t.elapsed());
        if !keep {
            return;
        }
        let t = std::time::Instant::now();
        let keep = self.get_info_fs(&mut op);
        self.count(STAGE_GET_INFO_FS, 1, t.elapsed());
        if !keep {
            return;
        }
        let t = std::time::Instant::now();
        self.pre_apply(&mut op);
        self.count(STAGE_PRE_APPLY, 1, t.elapsed());
        self.db_apply_queue(op);
    }

    /// scan2dbneed: what to read from the database for a scanned entry
    fn scan2dbneed(&self, op: &mut Op) {
        let mut status_scope = 0u32;
        let id = op.entry_id.unwrap_or_default();
        matching::add_matching_scopes_mask(&self.log, self.schema, self.pols, &self.fs_path, self.numbers, &id,
            &op.fs_attrs, true, &mut status_scope);
        // (diff_mask: lamplighter-diff's, empty for the daemon)
        if self.ep.detect_fake_mtime {
            op.db_attr_need.set_index(ATTR_INDEX_CREATION_TIME);
        }
        let cached = self.attrs_for_status_mask(status_scope);
        op.db_attr_need = op.db_attr_need.or(&and_not(&cached, &op.fs_attrs.mask));
        let has_type = op.fs_attrs.has(ATTR_INDEX_TYPE);
        let ty = op.fs_attrs.type_.clone();
        if has_type && ty != b"dir" {
            unset(&mut op.db_attr_need, ATTR_INDEX_DIRCOUNT);
        }
        if has_type && ty != b"file" {
            for i in [ATTR_INDEX_STRIPE_INFO, ATTR_INDEX_STRIPE_ITEMS] {
                unset(&mut op.db_attr_need, i);
                unset(&mut op.fs_attr_need, i);
            }
        }
        if has_type {
            if ty == b"symlink" {
                op.db_attr_need.set_index(ATTR_INDEX_LINK);
            } else {
                unset(&mut op.db_attr_need, ATTR_INDEX_LINK);
            }
        }
        if self.ep.match_classes {
            if self.updt.fileclass.when != UPDT_ALWAYS {
                op.db_attr_need.set_index(ATTR_INDEX_CLASS_UPDATE);
            }
            op.db_attr_need = op.db_attr_need.or(&and_not(&self.pols.global_fileset_mask, &op.fs_attrs.mask));
        }
    }

    /// EntryProc_get_info_db: whether the entry goes on
    fn get_info_db(&mut self, op: &mut Op) -> bool {
        if op.entry_id == Some(self.root_id) {
            self.display(LVL_DEBUG, b"Ignoring record for root directory");
            return false;
        }
        if !op.fs_attrs.has(ATTR_INDEX_FULLPATH) {
            self.display(LVL_CRIT, b"Error: missing info from FS scan");
            return false;
        }
        self.scan2dbneed(op);
        let id = op.entry_id.unwrap_or_default();
        if !is_null(&op.db_attr_need) {
            op.db_attrs = AttrSet { mask: op.db_attr_need, ..AttrSet::default() };
            match get::get(&mut self.lmgr, self.schema, &id, &mut op.db_attrs, self.numbers) {
                Ok(()) => {
                    op.db_exists = true;
                    let missing = and_not(&op.db_attr_need, &op.db_attrs.mask);
                    op.fs_attr_need = op.fs_attr_need.or(&missing);
                }
                Err(DB_NOT_EXISTS) => {
                    op.db_exists = false;
                    op.db_attrs.mask = AttrMask::NULL;
                }
                Err(rc) => {
                    self.display(LVL_CRIT, format!("Error {rc} retrieving entry {} from DB: {}.", id.to_str(),
                        lmgr_err2str(rc)).as_bytes());
                    op.db_exists = false;
                    op.db_attrs.mask = AttrMask::NULL;
                }
            }
        } else {
            // db_exists is a 1-bit field: an error code's low bit
            op.db_exists = get::exists(&mut self.lmgr, &id) & 1 != 0;
        }
        op.fs_attr_need.status |= self.all_status_mask();
        let is_link = op.fs_attrs.has(ATTR_INDEX_TYPE) && op.fs_attrs.type_ == b"symlink";
        if !op.db_exists {
            op.db_op = Some(DbOp::Insert);
            if !op.fs_attrs.has(ATTR_INDEX_CREATION_TIME) {
                op.fs_attrs.mask.set_index(ATTR_INDEX_CREATION_TIME);
                op.fs_attrs.creation_time = now() as u64;
            }
            if is_link && !op.fs_attrs.has(ATTR_INDEX_LINK) {
                op.fs_attr_need.set_index(ATTR_INDEX_LINK);
            } else {
                unset(&mut op.fs_attr_need, ATTR_INDEX_LINK);
            }
        } else {
            op.db_op = Some(DbOp::Update);
            if op.fs_attrs.has(ATTR_INDEX_TYPE) {
                // POSIX: inodes are recycled, read links again
                if !is_link || op.fs_attrs.has(ATTR_INDEX_LINK) {
                    unset(&mut op.fs_attr_need, ATTR_INDEX_LINK);
                } else {
                    op.fs_attr_need.set_index(ATTR_INDEX_LINK);
                }
            }
            if !op.fs_attrs.has(ATTR_INDEX_NAME) {
                op.fs_attr_need.set_index(ATTR_INDEX_NAME);
            }
            if !op.fs_attrs.has(ATTR_INDEX_PARENT_ID) {
                op.fs_attr_need.set_index(ATTR_INDEX_PARENT_ID);
            }
        }
        // (check_fullpath: FID builds only)
        true
    }

    /// EntryProc_get_info_fs: whether the entry goes on
    fn get_info_fs(&mut self, op: &mut Op) -> bool {
        let Some(path) = fs_or_db(op, ATTR_INDEX_FULLPATH).map(|a| a.fullpath.clone()) else {
            self.display(LVL_CRIT, b"Entry path is needed for retrieving file info");
            return false;
        };
        op.fs_attr_need = and_not(&op.fs_attr_need, &op.fs_attrs.mask);
        if self.ep.detect_fake_mtime && fs_or_db(op, ATTR_INDEX_CREATION_TIME).is_some()
            && op.fs_attrs.has(ATTR_INDEX_LAST_MOD) {
            self.check_and_warn_fake_mtime(op);
        }
        let id = op.entry_id.unwrap_or_default();
        if op.fs_attr_need.status != 0 {
            let mut merged = AttrSet::default();
            merge(self.schema, &mut merged, &op.fs_attrs, true);
            merge(self.schema, &mut merged, &op.db_attrs, false);
            op.fs_attr_need.status &= !self.all_status_mask();
            matching::add_matching_scopes_mask(&self.log, self.schema, self.pols, &self.fs_path, self.numbers, &id,
                &merged, true, &mut op.fs_attr_need.status);
            for (i, smi) in self.schema.reg.instances.iter().enumerate() {
                if op.fs_attr_need.status & (1 << i) == 0 || !crate::status::has_get_status(smi) {
                    continue;
                }
                self.display(LVL_FULL, format!("{}: retrieving status for policy '{}'", id.to_str(), smi.sm.name)
                    .as_bytes());
                let mut new_attrs = AttrSet::default();
                // this also check if entry is ignored for this policy
                let cfg = self.sm_cfgs.get(i).unwrap_or(&lamplighter_config::smcfg::SmConfig::None);
                let rc = crate::status::get_status(&self.log, smi, cfg, &id, &merged, &mut new_attrs);
                if rc.abs() == libc::ENOENT || rc.abs() == libc::ESTALE {
                    self.display(LVL_DEBUG, &lamplighter_config::cat!(b"Entry ", path, b" no longer exists"));
                    // scan: entry will be garbage collected at the end of
                    // the scan
                    return false;
                } else if rc != 0 {
                    self.display(LVL_MAJOR, &lamplighter_config::cat!(b"Failed to get status for ", path, b" (",
                        smi.sm.name.as_bytes(), format!(" status manager): error {rc}").as_bytes()));
                } else {
                    // merge/update attributes
                    merge(self.schema, &mut op.fs_attrs, &new_attrs, true);
                }
            }
        }
        if op.fs_attr_need.has_std(ATTR_INDEX_LINK) {
            if let Some(a) = fs_or_db(op, ATTR_INDEX_TYPE) {
                if a.type_ != b"symlink" {
                    unset(&mut op.fs_attr_need, ATTR_INDEX_LINK);
                }
            }
        }
        if op.fs_attr_need.has_std(ATTR_INDEX_LINK) {
            match readlink(&path) {
                Ok(target) => {
                    op.fs_attrs.mask.set_index(ATTR_INDEX_LINK);
                    op.fs_attrs.link = target;
                }
                Err(e) => self.display(LVL_MAJOR, &lamplighter_config::cat!(b"readlink failed on ", path, b": ",
                    crate::strerror(e).as_bytes())),
            }
        }
        if self.ep.match_classes {
            let db = op.db_attrs.clone();
            matching::match_classes(&self.log, self.schema, self.pols, &self.fs_path, self.numbers, &id,
                &mut op.fs_attrs, Some(&db));
        }
        true
    }

    /// time2human_helper
    fn time2human(&self, t: u64, attr: &str, op: &Op) -> String {
        let t = t as u32 as libc::time_t;
        // SAFETY: localtime_r and strftime with valid buffers.
        unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            if libc::localtime_r(&t, &mut tm).is_null() {
                let what = match fs_or_db(op, ATTR_INDEX_FULLPATH) {
                    Some(a) => String::from_utf8_lossy(lamplighter_config::cstr(&a.fullpath)).into_owned(),
                    None => op.entry_id.unwrap_or_default().to_str(),
                };
                self.display(LVL_MAJOR, format!("Invalid or corrupted {attr} detected for {what}: {t}").as_bytes());
                return "<out of range>".into();
            }
            let mut buf = [0u8; 128];
            let n = libc::strftime(buf.as_mut_ptr() as *mut libc::c_char, buf.len(), b"%Y/%m/%d %T\0".as_ptr() as *const libc::c_char, &tm);
            String::from_utf8_lossy(&buf[..n]).into_owned()
        }
    }

    /// check_and_warn_fake_mtime. The creation time it prints is the
    /// filesystem's, whichever it compared with (as C).
    fn check_and_warn_fake_mtime(&self, op: &Op) {
        let ctime = fs_or_db(op, ATTR_INDEX_CREATION_TIME).map(|a| a.creation_time).unwrap_or(0) as u32;
        let mtime = op.fs_attrs.last_mod as u32;
        let who = |op: &Op| match fs_or_db(op, ATTR_INDEX_FULLPATH) {
            Some(a) => format!("'{}'", String::from_utf8_lossy(lamplighter_config::cstr(&a.fullpath))),
            None => op.entry_id.unwrap_or_default().to_str(),
        };
        if mtime < ctime {
            let mt = self.time2human(mtime as u64, "mtime", op);
            let ct = self.time2human(op.fs_attrs.creation_time, "crtime", op);
            self.display(LVL_VERB, format!("Fake mtime detected for {}: mtime={mt}, creation={ct}", who(op)).as_bytes());
        } else if mtime as i64 > now() + 86400 {
            let mt = self.time2human(mtime as u64, "mtime", op);
            self.display(LVL_EVENT, format!("Fake mtime detected for {}: mtime={mt} is in the future", who(op)).as_bytes());
        }
    }

    /// EntryProc_pre_apply
    fn pre_apply(&mut self, op: &mut Op) {
        if op.db_op != Some(DbOp::Insert) {
            unset(&mut op.fs_attrs.mask, ATTR_INDEX_CREATION_TIME);
        }
        if op.db_op == Some(DbOp::Update) {
            let diff = what_diff(self.schema, &op.fs_attrs, &op.db_attrs, self.numbers);
            let mut keep = AttrMask::std((1 << ATTR_INDEX_PARENT_ID) | (1 << ATTR_INDEX_NAME));
            if diff.std & ((1 << ATTR_INDEX_PARENT_ID) | (1 << ATTR_INDEX_NAME)) != 0 {
                keep.std |= 1 << ATTR_INDEX_FULLPATH;
            }
            keep.std |= (1 << ATTR_INDEX_MD_UPDATE) | (1 << ATTR_INDEX_PATH_UPDATE);
            // diff | keep | ~db_mask
            let tmp = diff.or(&keep);
            let db = op.db_attrs.mask;
            let tmp = AttrMask { std: tmp.std | !db.std, status: tmp.status | !db.status,
                                 sm_info: tmp.sm_info | !db.sm_info };
            let m = &mut op.fs_attrs.mask;
            *m = AttrMask { std: m.std & tmp.std, status: m.status & tmp.status, sm_info: m.sm_info & tmp.sm_info };
            if self.updt.fileclass.when == UPDT_ALWAYS && !op.fs_attrs.has(ATTR_INDEX_FILECLASS) {
                unset(&mut op.fs_attrs.mask, ATTR_INDEX_CLASS_UPDATE);
            }
            if is_null(&op.fs_attrs.mask) {
                op.db_op = Some(DbOp::None);
            }
        }
        // attr_mask_unset_readonly
        for i in 0..32 {
            if is_read_only_field(i) {
                unset(&mut op.fs_attrs.mask, i);
            }
        }
    }

    /// DB_APPLY: queue the operation with the batch it can join, or apply
    /// that batch and start another (dbop_is_batchable)
    fn db_apply_queue(&mut self, op: Op) {
        if let Some(first) = self.batch.first() {
            let same = first.db_op == op.db_op;
            let ok = same && (op.db_op == Some(DbOp::None)
                || write::batch_compat(self.schema, &self.batch_mask, &op.fs_attrs.mask));
            if ok && self.batch.len() < self.ep.max_batch_size as usize {
                self.batch_mask = self.batch_mask.or(&op.fs_attrs.mask);
                self.batch.push(op);
                return;
            }
            self.flush();
        }
        self.batch_mask = op.fs_attrs.mask;
        self.batch.push(op);
        if self.ep.max_batch_size <= 1 {
            self.flush();
        }
    }

    /// Apply the waiting DB_APPLY operations.
    pub fn flush(&mut self) {
        let ops = std::mem::take(&mut self.batch);
        if ops.is_empty() {
            return;
        }
        let t = std::time::Instant::now();
        if ops.len() == 1 {
            self.db_apply(&ops[0]);
        } else {
            self.db_batch_apply(&ops);
        }
        self.count(STAGE_DB_APPLY, ops.len() as u64, t.elapsed());
    }

    /// EntryProc_db_apply
    fn db_apply(&mut self, op: &Op) {
        let id = op.entry_id.unwrap_or_default();
        let r = match op.db_op {
            Some(DbOp::Insert) => write::insert(&mut self.lmgr, self.schema, &id, &op.fs_attrs, false, self.numbers),
            Some(DbOp::Update) => write::update(&mut self.lmgr, self.schema, &id, &op.fs_attrs, self.numbers),
            _ => Ok(()),
        };
        if let Err(rc) = r {
            self.display(LVL_CRIT, format!("Error {rc} performing database operation: {}.", lmgr_err2str(rc)).as_bytes());
        }
    }

    /// EntryProc_db_batch_apply
    fn db_batch_apply(&mut self, ops: &[Op]) {
        let ids: Vec<EntryId> = ops.iter().map(|o| o.entry_id.unwrap_or_default()).collect();
        let attrs: Vec<AttrSet> = ops.iter().map(|o| o.fs_attrs.clone()).collect();
        let r = match ops[0].db_op {
            Some(DbOp::Insert) => write::batch_insert(&mut self.lmgr, self.schema, &ids, &attrs, false, self.numbers),
            Some(DbOp::Update) => write::batch_insert(&mut self.lmgr, self.schema, &ids, &attrs, true, self.numbers),
            _ => Ok(()),
        };
        if let Err(rc) = r {
            self.display(LVL_CRIT, format!("Error {rc} performing batch database operation: {}.", lmgr_err2str(rc))
                .as_bytes());
        }
    }

    /// EntryProc_rm_old_entries, after every operation before it, then
    /// the callback (db_special_op_callback)
    pub fn rm_old_entries(&mut self, gc: &GcOp) {
        self.flush();
        let t = std::time::Instant::now();
        if gc.gc_entries || gc.gc_names {
            let mut f = Filter::default();
            let v = FValue::Int(gc.attrs.md_update as i64);
            if gc.gc_entries {
                let _ = f.add(&self.log, ATTR_INDEX_MD_UPDATE, Cmp::LessThanStrict, v.clone(), 0);
            }
            if gc.gc_names {
                let _ = f.add(&self.log, ATTR_INDEX_PATH_UPDATE, Cmp::LessThanStrict, v, 0);
            }
            if gc.attrs.has(ATTR_INDEX_FULLPATH) {
                let mut p = lamplighter_config::cstr(&gc.attrs.fullpath).to_vec();
                p.extend_from_slice(b"/*");
                let _ = f.add(&self.log, ATTR_INDEX_FULLPATH, Cmp::Like, FValue::Str(Some(p)), 0);
            }
            self.lmgr.force_commit = true;
            let r = if self.pols.manage_deleted {
                remove::mass_soft_remove(&mut self.lmgr, self.schema, Some(&mut f), now(), None, self.numbers)
            } else {
                remove::mass_remove_entries(&mut self.lmgr, self.schema, Some(&mut f), None, self.numbers)
            };
            if let Err(rc) = r {
                self.display(LVL_CRIT, format!("Error: ListMgr MassRemove operation failed with code {rc}: {}",
                    lmgr_err2str(rc)).as_bytes());
            }
        }
        // db_special_op_callback
        logs::display(&self.log, LVL_VERB, crate::FSSCAN_TAG,
            format!("Callback from database for operation '{}'", gc.what).as_bytes());
        let _ = self.lmgr.set_var(lamplighter_listmgr::lmgr::vars::LAST_SCAN_PROCESSING_END_TIME,
            now().to_string().as_bytes());
        self.lmgr.force_commit = false;
        self.count(STAGE_RM_OLD_ENTRIES, 1, t.elapsed());
    }

    /// EntryProcessor_Terminate(flush) and EntryProcessor_DumpCurrentStages
    pub fn terminate(&mut self) {
        self.flush();
        let _ = self.lmgr.flush_commit();
        self.display(LVL_EVENT, b"Pipeline successfully flushed");
        self.dump_stats();
    }

    fn dump_stats(&mut self) {
        let s = |level: i32, msg: String| logs::display(&self.log, level, "STATS", msg.as_bytes());
        if self.log.debug_level < LVL_MAJOR {
            return;
        }
        s(LVL_MAJOR, "==== EntryProcessor Pipeline Stats ===".into());
        s(LVL_MAJOR, "Idle threads: 0".into());
        // the id and name constraints: none left once flushed
        s(LVL_MAJOR, "Id constraints count: 0 (hash min=0/max=0/avg=0.0)".into());
        s(LVL_MAJOR, "Name constraints count: 0 (hash min=0/max=0/avg=0.0)".into());
        s(LVL_MAJOR, format!("{:<18} | Wait | Curr | Done |     Total | ms/op |", "Stage"));
        for (i, st) in self.stats.iter().enumerate() {
            let name = self.ep.pipeline[i].name.strip_prefix("STAGE_").unwrap_or(self.ep.pipeline[i].name);
            let tpe = if st.total_processed != 0 {
                st.time.as_secs_f64() * 1000.0 / st.total_processed as f64
            } else {
                0.0
            };
            let mut line = format!("{i:2}: {name:<14} |{:5} | {:4} | {:4} | {:9} | {tpe:5.2} |", 0, 0, 0, st.total_processed);
            if st.nb_batches > 0 {
                let pct = if st.total_processed != 0 {
                    100.0 * st.total_batched as f32 / st.total_processed as f32
                } else {
                    0.0
                };
                line.push_str(&format!(" {pct:.2}% batched (avg batch size: {:.1})",
                    st.total_batched as f32 / st.nb_batches as f32));
            }
            s(LVL_MAJOR, line);
        }
        let n = &self.lmgr.nbop;
        s(LVL_MAJOR, format!("DB ops: get={}/ins={}/upd={}/rm={}", n[OPIDX_GET], n[OPIDX_INSERT], n[OPIDX_UPDATE],
            n[OPIDX_RM]));
        for st in self.stats.iter_mut() {
            *st = StageStats::default();
        }
    }
}

/// readlink, as C reads it into a RBH_PATH_MAX buffer
fn readlink(path: &[u8]) -> Result<Vec<u8>, i32> {
    let p = std::ffi::CString::new(lamplighter_config::cstr(path)).map_err(|_| libc::EINVAL)?;
    let mut buf = vec![0u8; 4096];
    // SAFETY: valid path and buffer.
    let n = unsafe { libc::readlink(p.as_ptr(), buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if n < 0 {
        return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
    }
    let n = n as usize;
    // a target of RBH_PATH_MAX bytes loses its last byte
    buf.truncate(if n >= 4096 { n - 1 } else { n });
    Ok(lamplighter_config::cstr(&buf).to_vec())
}

/// AttrMask helpers this module needs
trait HasStd {
    fn has_std(&self, i: u32) -> bool;
}

impl HasStd for AttrMask {
    fn has_std(&self, i: u32) -> bool {
        self.std & (1 << i) != 0
    }
}
