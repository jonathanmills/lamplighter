// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/entry_processor/std_pipeline.c (the
// stages a scanned entry goes through) (Copyright (C) CEA/DAM, CeCILL-C).

//! The standard pipeline's stages, for scans: GET_INFO_DB, GET_INFO_FS,
//! PRE_APPLY, DB_APPLY (one operation or a batch), and RM_OLD_ENTRIES at
//! the end of a scan. Each stage function works on an operation with the
//! worker's list manager connection and says where it goes next; the
//! entry processor (entryproc.rs) runs them.

use lamplighter_config::reload::setting;
use lamplighter_config::attrs::*;
use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_DEBUG, LVL_EVENT, LVL_FULL, LVL_MAJOR, LVL_VERB};
use lamplighter_config::modules::{LmgrConfig, UpdtParams, UPDT_ALWAYS};
use lamplighter_config::policies::Policies;
use lamplighter_config::scancfg::EntryProcConfig;
use lamplighter_listmgr::attrset::{merge, what_diff, AttrSet};
use lamplighter_listmgr::filter::{Cmp, FValue, Filter};
use lamplighter_listmgr::fsinfo::EntryId;
use lamplighter_listmgr::lmgr::Lmgr;
use lamplighter_listmgr::matching;
use lamplighter_listmgr::rc::*;
use lamplighter_listmgr::schema::{is_read_only_field, Schema, POSIX_ATTR_MASK};
use lamplighter_listmgr::{get, remove, write};
use lamplighter_tools::lmgr_err2str;

use crate::{now, ENTRYPROC_TAG};

/// The stages of the standard pipeline (CHGLOG_CLR in changelog builds)
pub const STAGE_GET_FID: usize = 0;
pub const STAGE_GET_INFO_DB: usize = 1;
pub const STAGE_GET_INFO_FS: usize = 2;
pub const STAGE_PRE_APPLY: usize = 3;
pub const STAGE_DB_APPLY: usize = 4;
#[cfg(feature = "changelogs")]
pub const STAGE_CHGLOG_CLR: usize = 5;
#[cfg(feature = "changelogs")]
pub const STAGE_RM_OLD_ENTRIES: usize = 6;
#[cfg(not(feature = "changelogs"))]
pub const STAGE_RM_OLD_ENTRIES: usize = 5;

/// db_op_type
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DbOp {
    None,
    Insert,
    Update,
    /// changelog records: a name removed, the entry removed, or moved to
    /// SOFT_RM
    RemoveOne,
    RemoveLast,
    SoftRemove,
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
    /// db_stripe_ok: the database's stripes are current (not written)
    pub db_stripe_ok: bool,
    /// a changelog record's operation (extra_info, the callback)
    #[cfg(feature = "changelogs")]
    pub cl: Option<Box<crate::chglog::ClOp>>,
    /// GET_INFO_DB found this operation's FID (an UNLINK's, by its parent
    /// and name): register it first, and unblock the stage
    pub unblock: bool,
    /// the end-of-scan operation (RM_OLD_ENTRIES, with its callback)
    pub gc: Option<GcOp>,
}

/// Where an operation goes after a stage (EntryProcessor_Acknowledge)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    Stage(usize),
    /// out of the pipeline
    Remove,
}

pub(crate) fn and_not(a: &AttrMask, b: &AttrMask) -> AttrMask {
    AttrMask { std: a.std & !b.std, status: a.status & !b.status, sm_info: a.sm_info & !b.sm_info }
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

pub(crate) fn is_null(m: &AttrMask) -> bool {
    m.std == 0 && m.status == 0 && m.sm_info == 0
}

/// ATTR_FSorDB: the attribute from the filesystem, or else the database
pub(crate) fn fs_or_db(op: &Op, i: u32) -> Option<&AttrSet> {
    if op.fs_attrs.has(i) {
        Some(&op.fs_attrs)
    } else if op.db_attrs.has(i) {
        Some(&op.db_attrs)
    } else {
        None
    }
}

/// What the stages read (shared by the workers).
pub struct Ctx<'a> {
    pub log: LogState,
    pub schema: &'a Schema<'a>,
    pub pols: &'a Policies,
    pub updt: &'a UpdtParams,
    pub ep: &'a EntryProcConfig,
    /// for the workers' connections
    pub lmgr_cfg: &'a LmgrConfig,
    pub fs_path: Vec<u8>,
    pub root_id: EntryId,
    pub numbers: bool,
    /// the status manager instances' configurations (by instance)
    pub sm_cfgs: Vec<lamplighter_config::smcfg::SmConfig>,
    /// entry_proc_conf.match_classes (off when there is no fileclass)
    pub match_classes: bool,
    /// the filesystem (FID builds: its .lustre directories and FIDs)
    pub fs: lamplighter_listmgr::fsinfo::FsInfo,
    /// global_config.fs_type is "lustre"
    pub is_lustre: bool,
    /// global_config.lustre_projid
    pub lustre_projid: bool,
    /// global_config.last_access_only_atime (a reload changes it)
    pub last_access_only_atime: bool,
    /// --diff: the daemon's (its mask), or lamplighter-diff's own pipeline
    pub diff: Option<std::sync::Arc<crate::diffpipe::DiffArg>>,
}

impl<'a> Ctx<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(log: LogState, schema: &'a Schema<'a>, pols: &'a Policies, updt: &'a UpdtParams, ep: &'a EntryProcConfig,
               lmgr_cfg: &'a LmgrConfig, fs_path: Vec<u8>, root_id: EntryId, numbers: bool) -> Ctx<'a> {
        Ctx { log, schema, pols, updt, ep, lmgr_cfg, fs_path, root_id, numbers, sm_cfgs: Vec::new(),
              match_classes: ep.match_classes, fs: Default::default(), is_lustre: false, lustre_projid: false,
              last_access_only_atime: false, diff: None }
    }

    pub(crate) fn display(&self, level: i32, msg: &[u8]) {
        logs::display(&self.log, level, ENTRYPROC_TAG, msg);
    }

    /// A stage's function for one operation: where it goes next
    pub fn run_stage(&self, lmgr: &mut Lmgr, stage: usize, op: &mut Op) -> Next {
        if self.diff_pipeline() {
            return self.diff_run_stage(lmgr, stage, op);
        }
        match stage {
            STAGE_GET_INFO_DB => self.get_info_db(lmgr, op),
            STAGE_GET_INFO_FS => self.get_info_fs(op),
            STAGE_PRE_APPLY => {
                self.pre_apply(op);
                Next::Stage(STAGE_DB_APPLY)
            }
            STAGE_DB_APPLY => {
                self.db_apply(lmgr, op);
                self.after_db_apply(op)
            }
            #[cfg(feature = "changelogs")]
            STAGE_CHGLOG_CLR => {
                self.chglog_clr(lmgr, op);
                Next::Remove
            }
            STAGE_GET_FID => self.get_fid(op),
            // RM_OLD_ENTRIES: the special operation
            _ => Next::Remove,
        }
    }

    /// DB_APPLY's batch function
    pub fn run_batch(&self, lmgr: &mut Lmgr, ops: &mut [Op]) -> Next {
        if self.diff_pipeline() {
            self.diff_batch_apply(lmgr, ops);
            return Next::Remove;
        }
        self.db_batch_apply(lmgr, ops);
        self.after_db_apply(&ops[0])
    }

    /// After DB_APPLY: a changelog record's operation goes to CHGLOG_CLR
    /// (its callback), others leave the pipeline
    fn after_db_apply(&self, op: &Op) -> Next {
        #[cfg(feature = "changelogs")]
        if op.cl.is_some() {
            return Next::Stage(STAGE_CHGLOG_CLR);
        }
        let _ = op;
        Next::Remove
    }

    /// skip_record: a changelog record is acknowledged, nothing written;
    /// anything else leaves the pipeline
    pub(crate) fn skip_record(&self, op: &Op) -> Next {
        self.after_db_apply(op)
    }

    /// dbop_is_batchable
    pub fn dbop_is_batchable(&self, first: &Op, next: &Op, full_mask: &mut AttrMask) -> bool {
        if self.diff_pipeline() {
            return self.diff_batchable(first, next, full_mask);
        }
        // (only insertions, updates and no-ops are batched)
        if !matches!(first.db_op, Some(DbOp::Insert | DbOp::Update | DbOp::None)) || first.db_op != next.db_op {
            return false;
        }
        if first.db_op == Some(DbOp::None) {
            return true;
        }
        if write::batch_compat(self.schema, full_mask, &next.fs_attrs.mask) {
            *full_mask = full_mask.or(&next.fs_attrs.mask);
            return true;
        }
        false
    }

    /// all_status_mask
    fn all_status_mask(&self) -> u32 {
        let n = self.schema.reg.instances.len() as u32;
        if n >= 32 { u32::MAX } else { (1u32 << n) - 1 }
    }

    /// attrs_for_status_mask(mask, fresh)
    pub(crate) fn attrs_for_status(&self, status: u32, fresh: bool) -> AttrMask {
        let mut out = AttrMask::NULL;
        for (i, smi) in self.schema.reg.instances.iter().enumerate() {
            if status & (1 << i) != 0 {
                out = out.or(if fresh { &smi.status_mask_fresh } else { &smi.status_mask_cached });
            }
        }
        out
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

    /// scan2dbneed: what to read from the database for a scanned entry
    fn scan2dbneed(&self, op: &mut Op) {
        let mut status_scope = 0u32;
        let id = op.entry_id.unwrap_or_default();
        matching::add_matching_scopes_mask(&self.log, self.schema, self.pols, &self.fs_path, self.numbers, &id,
            &op.fs_attrs, true, &mut status_scope);
        // the daemon's --diff: its attributes, from both sides
        let diff = self.diff_mask();
        op.db_attr_need = op.db_attr_need.or(&diff);
        op.fs_attr_need = op.fs_attr_need.or(&and_not(&diff, &op.fs_attrs.mask));
        if setting::detect_fake_mtime(self.ep.detect_fake_mtime) {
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
        if setting::match_classes(self.match_classes) {
            if setting::fileclass_when(self.updt.fileclass.when) != UPDT_ALWAYS {
                op.db_attr_need.set_index(ATTR_INDEX_CLASS_UPDATE);
            }
            op.db_attr_need = op.db_attr_need.or(&and_not(&self.pols.global_fileset_mask, &op.fs_attrs.mask));
        }
    }

    /// EntryProc_get_info_db: whether the entry goes on
    /// EntryProc_get_fid: the FID of a scanned entry, from its parent's
    /// FID and its name, or its path
    pub(crate) fn get_fid(&self, op: &mut Op) -> Next {
        #[cfg(feature = "fid")]
        {
            let fs = &self.fs;
            let a = &op.fs_attrs;
            let path = if a.has(ATTR_INDEX_PARENT_ID) && a.has(ATTR_INDEX_NAME) {
                lamplighter_config::cat!(fs.fid_path(&a.parent_id), b"/", a.name)
            } else if a.has(ATTR_INDEX_FULLPATH) {
                a.fullpath.clone()
            } else {
                self.display(LVL_CRIT, b"Error: not enough information to get fid: parent_id/name or fullpath needed");
                return Next::Remove;
            };
            let mut r = lamplighter_listmgr::lustre::path2fid(&self.log, &path);
            // Lustre 2.3: -EINVAL when the parent is the root (LU-3245)
            if r == Err(-libc::EINVAL) && a.has(ATTR_INDEX_FULLPATH) {
                r = lamplighter_listmgr::lustre::path2fid(&self.log, &a.fullpath);
            }
            match r {
                Ok(id) => {
                    op.entry_id = Some(id);
                    Next::Stage(STAGE_GET_INFO_DB)
                }
                Err(_) => Next::Remove,
            }
        }
        #[cfg(not(feature = "fid"))]
        {
            let _ = op;
            self.display(LVL_CRIT, b"Error: unexpected stage in a filesystem with no fid: STAGE_GET_FID.");
            Next::Remove
        }
    }

    /// is_lustre_special: <root>/.lustre or <root>/.lustre/fid
    fn is_lustre_special(&self, op: &Op) -> bool {
        #[cfg(feature = "fid")]
        {
            let fs = &self.fs;
            if let Some(id) = op.entry_id {
                if id == fs.dot_lustre_fid || id == fs.fid_fid {
                    self.display(LVL_DEBUG, format!("Ignoring special lustre directory {}", id.to_str()).as_bytes());
                    return true;
                }
            } else {
                let a = &op.fs_attrs;
                if a.has(ATTR_INDEX_PARENT_ID) && a.has(ATTR_INDEX_NAME) && a.parent_id == self.root_id
                    && a.name == b".lustre" {
                    self.display(LVL_DEBUG, &lamplighter_config::cat!(format!("Ignoring special lustre directory {}/",
                        self.root_id.to_str()).as_bytes(), a.name));
                    return true;
                }
                if let Some(x) = fs_or_db(op, ATTR_INDEX_FULLPATH) {
                    if x.fullpath == fs.dot_lustre_dir() {
                        self.display(LVL_DEBUG, &lamplighter_config::cat!(b"Ignoring special lustre directory <",
                            x.fullpath, b">"));
                        return true;
                    }
                }
            }
        }
        let _ = op;
        false
    }

    /// check_fullpath (FID builds): a relative path from the database
    /// (under an unknown directory) means the path must be updated
    pub(crate) fn check_fullpath(&self, op: &mut Op) {
        let id = op.entry_id.unwrap_or_default();
        let (attrs, need) = (&mut op.db_attrs, &mut op.fs_attr_need);
        if !attrs.has(ATTR_INDEX_FULLPATH) || attrs.fullpath.first() == Some(&b'/') {
            return;
        }
        #[cfg(feature = "fid")]
        if let Some(slash) = attrs.fullpath.iter().position(|&c| c == b'/') {
            let parent = &attrs.fullpath[..slash];
            let rest = &attrs.fullpath[slash + 1..];
            match EntryId::scan_sfid(parent) {
                None => self.display(LVL_MAJOR, &lamplighter_config::cat!(format!("Entry {} has an inconsistent \
                    relative path: ", id.to_str()).as_bytes(), attrs.fullpath)),
                Some(pid) if !rest.contains(&b'/') => self.display(LVL_EVENT, &lamplighter_config::cat!(format!(
                    "Parent dir for entry {} is unknown (parent: {}, child name: '", id.to_str(), pid.to_str())
                    .as_bytes(), rest, b"'): updating entry path info")),
                // FIXME in C: the parent information of an upper entry
                // should be updated
                Some(_) => {}
            }
        }
        let _ = id;
        unset(&mut attrs.mask, ATTR_INDEX_FULLPATH);
        need.std |= (1 << ATTR_INDEX_PARENT_ID) | (1 << ATTR_INDEX_NAME) | (1 << ATTR_INDEX_FULLPATH);
    }

    /// check_stripe_info: whether the database's stripes are current
    #[cfg(feature = "lustre")]
    pub(crate) fn check_stripe_info(&self, lmgr: &mut Lmgr, op: &mut Op) {
        use lamplighter_listmgr::get::{check_stripe, VALID_EXISTS};
        let id = op.entry_id.unwrap_or_default();
        if !op.fs_attrs.has(ATTR_INDEX_STRIPE_INFO) {
            if check_stripe(lmgr, &id, VALID_EXISTS) != DB_SUCCESS {
                self.display(LVL_DEBUG, format!("{}: stripe information is missing/invalid in DB", id.to_str())
                    .as_bytes());
                if !(op.fs_attrs.has(ATTR_INDEX_STRIPE_INFO) && op.fs_attrs.has(ATTR_INDEX_STRIPE_ITEMS)) {
                    op.fs_attr_need.set_index(ATTR_INDEX_STRIPE_INFO);
                    op.fs_attr_need.set_index(ATTR_INDEX_STRIPE_ITEMS);
                }
            } else {
                op.db_stripe_ok = true;
            }
        } else if check_stripe(lmgr, &id, op.fs_attrs.stripe_info.validator) == DB_SUCCESS {
            op.db_stripe_ok = true;
        } else {
            self.display(LVL_DEBUG, format!("{}: stripe information has changed", id.to_str()).as_bytes());
        }
    }

    fn get_info_db(&self, lmgr: &mut Lmgr, op: &mut Op) -> Next {
        if op.entry_id == Some(self.root_id) {
            self.display(LVL_DEBUG, b"Ignoring record for root directory");
            return Next::Remove;
        }
        if self.is_lustre_special(op) {
            return Next::Remove;
        }
        #[cfg(feature = "changelogs")]
        if op.cl.is_some() {
            return self.get_info_db_cl(lmgr, op);
        }
        if !op.fs_attrs.has(ATTR_INDEX_FULLPATH) {
            self.display(LVL_CRIT, b"Error: missing info from FS scan");
            return Next::Remove;
        }
        self.scan2dbneed(op);
        let id = op.entry_id.unwrap_or_default();
        if !is_null(&op.db_attr_need) {
            op.db_attrs = AttrSet { mask: op.db_attr_need, ..AttrSet::default() };
            match get::get(lmgr, self.schema, &id, &mut op.db_attrs, self.numbers) {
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
            op.db_exists = get::exists(lmgr, &id) & 1 != 0;
        }
        op.fs_attr_need.status |= self.all_status_mask();
        let is_link = op.fs_attrs.has(ATTR_INDEX_TYPE) && op.fs_attrs.type_ == b"symlink";
        #[cfg(feature = "lustre")]
        let is_file = op.fs_attrs.has(ATTR_INDEX_TYPE) && op.fs_attrs.type_ == b"file";
        if !op.db_exists {
            op.db_op = Some(DbOp::Insert);
            if !op.fs_attrs.has(ATTR_INDEX_CREATION_TIME) {
                op.fs_attrs.mask.set_index(ATTR_INDEX_CREATION_TIME);
                op.fs_attrs.creation_time = now() as u64;
            }
            // the stripes of a file, unless the scan got them
            #[cfg(feature = "lustre")]
            if is_file && !(op.fs_attrs.has(ATTR_INDEX_STRIPE_INFO) && op.fs_attrs.has(ATTR_INDEX_STRIPE_ITEMS)) {
                op.fs_attr_need.set_index(ATTR_INDEX_STRIPE_INFO);
                op.fs_attr_need.set_index(ATTR_INDEX_STRIPE_ITEMS);
            }
            if is_link && !op.fs_attrs.has(ATTR_INDEX_LINK) {
                op.fs_attr_need.set_index(ATTR_INDEX_LINK);
            } else {
                unset(&mut op.fs_attr_need, ATTR_INDEX_LINK);
            }
        } else {
            op.db_op = Some(DbOp::Update);
            if op.fs_attrs.has(ATTR_INDEX_TYPE) {
                // POSIX: inodes are recycled, read links again; Lustre: a
                // link known from the filesystem or the database is kept
                #[cfg(feature = "lustre")]
                let known = fs_or_db(op, ATTR_INDEX_LINK).is_some();
                #[cfg(not(feature = "lustre"))]
                let known = op.fs_attrs.has(ATTR_INDEX_LINK);
                if !is_link || known {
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
            #[cfg(feature = "lustre")]
            if is_file && self.is_lustre {
                self.check_stripe_info(lmgr, op);
            }
        }
        self.check_fullpath(op);
        Next::Stage(STAGE_GET_INFO_FS)
    }

    /// EntryProc_get_info_fs: whether the entry goes on
    pub(crate) fn get_info_fs(&self, op: &mut Op) -> Next {
        #[cfg(feature = "fid")]
        let path = self.fs.fid_path(&op.entry_id.unwrap_or_default());
        #[cfg(not(feature = "fid"))]
        let Some(path) = fs_or_db(op, ATTR_INDEX_FULLPATH).map(|a| a.fullpath.clone()) else {
            self.display(LVL_CRIT, b"Entry path is needed for retrieving file info");
            return Next::Remove;
        };
        {
            let need = &op.fs_attr_need;
            let b = |x: bool| x as u32;
            let mut names = Vec::new();
            for (i, smi) in self.schema.reg.instances.iter().enumerate() {
                if need.status & (1 << i) != 0 {
                    if !names.is_empty() {
                        names.push(b',');
                    }
                    names.extend_from_slice(&smi.instance_name);
                }
            }
            let projid = if cfg!(feature = "lustre") && !self.diff_pipeline() {
                format!(", Getprojid={}", b(need.has_std(ATTR_INDEX_PROJID)))
            } else {
                String::new()
            };
            self.display(LVL_FULL, &lamplighter_config::cat!(format!("{}: Getattr={}, Getpath={}, Readlink={}, \
                Getstatus(", op.entry_id.unwrap_or_default().to_str(), b(need.std & POSIX_ATTR_MASK != 0),
                b(need.std & ((1 << ATTR_INDEX_FULLPATH) | (1 << ATTR_INDEX_NAME) | (1 << ATTR_INDEX_PARENT_ID)
                    | (1 << ATTR_INDEX_DEPTH)) != 0), b(need.has_std(ATTR_INDEX_LINK))).as_bytes(), names,
                format!("), Getstripe={}{projid}", b(need.has_std(ATTR_INDEX_STRIPE_INFO)
                    || need.has_std(ATTR_INDEX_STRIPE_ITEMS))).as_bytes()));
        }
        op.fs_attr_need = and_not(&op.fs_attr_need, &op.fs_attrs.mask);
        #[cfg(feature = "changelogs")]
        if let Some(next) = self.get_info_fs_cl(op, &path) {
            return next;
        }
        if setting::detect_fake_mtime(self.ep.detect_fake_mtime) && fs_or_db(op, ATTR_INDEX_CREATION_TIME).is_some()
            && op.fs_attrs.has(ATTR_INDEX_LAST_MOD) {
            self.check_and_warn_fake_mtime(op);
        }
        #[cfg(feature = "lustre")]
        {
            let need_stripe = |op: &Op| op.fs_attr_need.has_std(ATTR_INDEX_STRIPE_INFO)
                || op.fs_attr_need.has_std(ATTR_INDEX_STRIPE_ITEMS);
            // stripes only for files
            if need_stripe(op) && fs_or_db(op, ATTR_INDEX_TYPE).is_some_and(|a| a.type_ != b"file") {
                unset(&mut op.fs_attr_need, ATTR_INDEX_STRIPE_INFO);
                unset(&mut op.fs_attr_need, ATTR_INDEX_STRIPE_ITEMS);
            }
            if need_stripe(op) {
                match lamplighter_listmgr::lustre::stripe_by_path(&self.log, &path) {
                    Ok((info, items)) => {
                        op.fs_attrs.mask.set_index(ATTR_INDEX_STRIPE_INFO);
                        op.fs_attrs.mask.set_index(ATTR_INDEX_STRIPE_ITEMS);
                        op.fs_attrs.stripe_info = info;
                        op.fs_attrs.stripe_items = items;
                    }
                    Err(_) => {
                        unset(&mut op.fs_attrs.mask, ATTR_INDEX_STRIPE_INFO);
                        unset(&mut op.fs_attrs.mask, ATTR_INDEX_STRIPE_ITEMS);
                    }
                }
            }
            // projid: files and directories
            let t = fs_or_db(op, ATTR_INDEX_TYPE).map(|a| a.type_.clone());
            if self.lustre_projid && !self.diff_pipeline() && op.fs_attr_need.has_std(ATTR_INDEX_PROJID)
                && t.as_deref().is_some_and(|t| t == b"file" || t == b"dir") {
                let rc = lamplighter_listmgr::lustre::project_get_id(&self.log, &path);
                if rc < 0 {
                    self.display(LVL_MAJOR, &lamplighter_config::cat!(b"Failed to get lustre projid for ", path, b" (",
                        t.unwrap_or_default(), format!("): error {rc}").as_bytes()));
                } else {
                    self.display(LVL_FULL, format!("{}: projid={rc}", op.entry_id.unwrap_or_default().to_str())
                        .as_bytes());
                    op.fs_attrs.mask.set_index(ATTR_INDEX_PROJID);
                    op.fs_attrs.projid = rc as u32;
                }
            }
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
                // the configuration as a reload left it (modeguard's masks)
                let live = lamplighter_config::reload::sm_configs();
                let cfg = live.as_deref().unwrap_or(&self.sm_cfgs).get(i)
                    .unwrap_or(&lamplighter_config::smcfg::SmConfig::None);
                let rc = crate::status::get_status(&self.log, smi, cfg, &id, &path, &self.fs_path, &merged,
                    &mut new_attrs);
                if rc.abs() == libc::ENOENT || rc.abs() == libc::ESTALE {
                    self.display(LVL_DEBUG, &lamplighter_config::cat!(b"Entry ", path, b" no longer exists"));
                    // scan: entry will be garbage collected at the end of
                    // the scan
                    return self.skip_record(op);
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
        // (lamplighter-diff: no special files, no fileclasses)
        if self.diff_pipeline() {
            return Next::Stage(STAGE_PRE_APPLY);
        }
        // FIXME in C: some special files should not be inserted at all
        if self.is_lustre_special(op) {
            return self.skip_record(op);
        }
        if setting::match_classes(self.match_classes) {
            let db = op.db_attrs.clone();
            matching::match_classes(&self.log, self.schema, self.pols, &self.fs_path, self.numbers, &id,
                &mut op.fs_attrs, Some(&db));
        }
        Next::Stage(STAGE_PRE_APPLY)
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
    fn pre_apply(&self, op: &mut Op) {
        if op.db_op != Some(DbOp::Insert) {
            unset(&mut op.fs_attrs.mask, ATTR_INDEX_CREATION_TIME);
        }
        // nlink: not the filesystem's for a changelog record
        #[cfg(feature = "changelogs")]
        let is_cl = if let Some(cl) = op.cl.as_ref() {
            if cl.rec.type_ == crate::chglog::CL_CREATE {
                op.fs_attrs.mask.set_index(ATTR_INDEX_NLINK);
                op.fs_attrs.nlink = 1;
            } else if cl.rec.type_ == crate::chglog::CL_HARDLINK && op.db_attrs.has(ATTR_INDEX_NLINK) {
                op.fs_attrs.mask.set_index(ATTR_INDEX_NLINK);
                op.fs_attrs.nlink = op.db_attrs.nlink + 1;
            }
            true
        } else {
            false
        };
        #[cfg(not(feature = "changelogs"))]
        let is_cl = false;
        if op.db_op == Some(DbOp::Update) {
            let diff = what_diff(self.schema, &op.fs_attrs, &op.db_attrs, self.numbers);
            let mut keep = AttrMask::std((1 << ATTR_INDEX_PARENT_ID) | (1 << ATTR_INDEX_NAME));
            if diff.std & ((1 << ATTR_INDEX_PARENT_ID) | (1 << ATTR_INDEX_NAME)) != 0 {
                keep.std |= 1 << ATTR_INDEX_FULLPATH;
            }
            // (a scan keeps them, so that they are not cleaned at its end)
            if !is_cl {
                keep.std |= (1 << ATTR_INDEX_MD_UPDATE) | (1 << ATTR_INDEX_PATH_UPDATE);
            }
            // diff | keep | ~db_mask
            let tmp = diff.or(&keep);
            let db = op.db_attrs.mask;
            let tmp = AttrMask { std: tmp.std | !db.std, status: tmp.status | !db.status,
                                 sm_info: tmp.sm_info | !db.sm_info };
            let m = &mut op.fs_attrs.mask;
            *m = AttrMask { std: m.std & tmp.std, status: m.status & tmp.status, sm_info: m.sm_info & tmp.sm_info };
            if setting::fileclass_when(self.updt.fileclass.when) == UPDT_ALWAYS && !op.fs_attrs.has(ATTR_INDEX_FILECLASS) {
                unset(&mut op.fs_attrs.mask, ATTR_INDEX_CLASS_UPDATE);
            }
            #[cfg(feature = "lustre")]
            if op.db_stripe_ok {
                unset(&mut op.fs_attrs.mask, ATTR_INDEX_STRIPE_INFO);
                unset(&mut op.fs_attrs.mask, ATTR_INDEX_STRIPE_ITEMS);
            }
            if is_null(&op.fs_attrs.mask) {
                op.db_op = Some(DbOp::None);
            } else {
                // the daemon's --diff (the attributes changed in its mask)
                let mut display = AttrMask { std: diff.std & self.diff_mask().std, status: diff.status
                    & self.diff_mask().status, sm_info: diff.sm_info & self.diff_mask().sm_info };
                if diff.std & ((1 << ATTR_INDEX_PARENT_ID) | (1 << ATTR_INDEX_NAME)) != 0 {
                    display.std |= 1 << ATTR_INDEX_FULLPATH;
                }
                self.pre_apply_diff(op, Some((&diff, &display)));
            }
        } else {
            self.pre_apply_diff(op, None);
        }
        // attr_mask_unset_readonly
        for i in 0..32 {
            if is_read_only_field(i) {
                unset(&mut op.fs_attrs.mask, i);
            }
        }
    }

    /// EntryProc_db_apply
    /// OP_TYPE_SOFT_REMOVE
    fn soft_remove(&self, lmgr: &mut Lmgr, id: &EntryId, attrs: &AttrSet) -> Result<(), i32> {
        let mut a = attrs.clone();
        if self.log.debug_level() >= LVL_DEBUG {
            let m = AttrMask::std((1 << ATTR_INDEX_FULLPATH) | (1 << ATTR_INDEX_PARENT_ID) | (1 << ATTR_INDEX_NAME))
                .or(&crate::status::softrm_mask(self.schema.reg));
            let shown = lamplighter_listmgr::attrset::print_attrs_brief(self.schema, &a, &m, self.numbers);
            self.display(LVL_DEBUG, &lamplighter_config::cat!(format!("SoftRemove({},", id.to_str()).as_bytes(),
                shown, b")"));
        }
        // FIXME in C: the remove time should come from the changelog
        a.mask.set_index(ATTR_INDEX_RM_TIME);
        a.rm_time = now() as u32;
        remove::soft_remove(lmgr, self.schema, id, &a, self.numbers)
    }

    pub(crate) fn db_apply(&self, lmgr: &mut Lmgr, op: &Op) {
        let id = op.entry_id.unwrap_or_default();
        let r = match op.db_op {
            Some(DbOp::Insert) => {
                self.display(LVL_FULL, format!("Insert({})", id.to_str()).as_bytes());
                write::insert(lmgr, self.schema, &id, &op.fs_attrs, false, self.numbers)
            }
            Some(DbOp::Update) => {
                self.display(LVL_FULL, format!("Update({})", id.to_str()).as_bytes());
                write::update(lmgr, self.schema, &id, &op.fs_attrs, self.numbers)
            }
            Some(DbOp::RemoveOne) => {
                self.display(LVL_FULL, format!("RemoveOne({})", id.to_str()).as_bytes());
                write::remove(lmgr, &id, Some(&op.fs_attrs), false)
            }
            Some(DbOp::RemoveLast) => {
                self.display(LVL_FULL, format!("RemoveLast({})", id.to_str()).as_bytes());
                write::remove(lmgr, &id, Some(&op.fs_attrs), true)
            }
            Some(DbOp::SoftRemove) => self.soft_remove(lmgr, &id, &op.fs_attrs),
            _ => {
                self.display(LVL_FULL, format!("NoOp({})", id.to_str()).as_bytes());
                Ok(())
            }
        };
        if let Err(rc) = r {
            self.display(LVL_CRIT, format!("Error {rc} performing database operation: {}.", lmgr_err2str(rc)).as_bytes());
        }
    }

    /// EntryProc_db_batch_apply
    pub(crate) fn db_batch_apply(&self, lmgr: &mut Lmgr, ops: &[Op]) {
        let ids: Vec<EntryId> = ops.iter().map(|o| o.entry_id.unwrap_or_default()).collect();
        let attrs: Vec<AttrSet> = ops.iter().map(|o| o.fs_attrs.clone()).collect();
        let n = ops.len();
        let r = match ops[0].db_op {
            Some(other @ (DbOp::RemoveOne | DbOp::RemoveLast | DbOp::SoftRemove)) => {
                self.display(LVL_CRIT, format!("Unexpected operation for batch op: {}", other as i32).as_bytes());
                Err(-1)
            }
            Some(DbOp::Insert) => {
                self.display(LVL_FULL, format!("BatchInsert({n} ops: {}...)", ids[0].to_str()).as_bytes());
                write::batch_insert(lmgr, self.schema, &ids, &attrs, false, self.numbers)
            }
            Some(DbOp::Update) => {
                self.display(LVL_FULL, format!("BatchUpdate({n} ops: {}...)", ids[0].to_str()).as_bytes());
                write::batch_insert(lmgr, self.schema, &ids, &attrs, true, self.numbers)
            }
            _ => {
                self.display(LVL_FULL, format!("NoOp({n} ops: {}...)", ids[0].to_str()).as_bytes());
                Ok(())
            }
        };
        if let Err(rc) = r {
            self.display(LVL_CRIT, format!("Error {rc} performing batch database operation: {}.", lmgr_err2str(rc))
                .as_bytes());
        }
    }

    /// EntryProc_rm_old_entries: the removal of what the scan did not see,
    /// then the callback (always, to unblock the scan)
    pub fn rm_old_entries(&self, lmgr: &mut Lmgr, gc: &GcOp, callback: impl FnOnce(&mut Lmgr)) {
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
            lmgr.force_commit = true;
            // the daemon's --diff: each removed entry ("--<id>")
            let mut print = |id: &EntryId| crate::diffpipe::out(format!("--{}", id.to_str()).as_bytes());
            let with_diff = !is_null(&self.diff_mask());
            let r = if self.pols.manage_deleted {
                remove::mass_soft_remove(lmgr, self.schema, Some(&mut f), now(),
                    if with_diff { Some(&mut print) } else { None }, self.numbers)
            } else {
                remove::mass_remove_entries(lmgr, self.schema, Some(&mut f),
                    if with_diff { Some(&mut print) } else { None }, self.numbers)
            };
            if let Err(rc) = r {
                self.display(LVL_CRIT, format!("Error: ListMgr MassRemove operation failed with code {rc}: {}",
                    lmgr_err2str(rc)).as_bytes());
            }
        }
        callback(lmgr);
        lmgr.force_commit = false;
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
pub(crate) trait HasStd {
    fn has_std(&self, i: u32) -> bool;
}

impl HasStd for AttrMask {
    fn has_std(&self, i: u32) -> bool {
        self.std & (1 << i) != 0
    }
}
