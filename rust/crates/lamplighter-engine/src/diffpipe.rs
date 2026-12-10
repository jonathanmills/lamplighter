// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/entry_processor/diff_pipeline.c, and the
// diff display of std_pipeline.c (EntryProc_pre_apply, mass_rm_cb)
// (Copyright (C) CEA/DAM, CeCILL-C).

//! Differences between the filesystem and the database (stage 7):
//! lamplighter-diff's own pipeline (GET_FID, GET_INFO_DB, GET_INFO_FS,
//! REPORT_DIFF, APPLY, REPORT_RM), which prints them and applies them to
//! the database, or reverts them in the filesystem; and the daemon's
//! `--diff`, which prints them while the standard pipeline applies them.
//! Lines go to stdout: "-<id> <attrs>" and "+<id> <attrs>" for a change,
//! "++<id> <attrs>" for a new entry, "--<id> [path=...]" for one removed.

use std::io::Write;

use lamplighter_config::attrs::*;
use lamplighter_config::cat;
use lamplighter_config::logs::LVL_CRIT;
use lamplighter_listmgr::attrset::{print_attrs_brief, what_diff, AttrSet};
use lamplighter_listmgr::filter::{Cmp, FValue, Filter};
use lamplighter_listmgr::fsinfo::EntryId;
use lamplighter_listmgr::get;
use lamplighter_listmgr::lmgr::Lmgr;
use lamplighter_listmgr::matching;
use lamplighter_listmgr::rc::*;
use lamplighter_listmgr::schema::is_read_only_field;
use lamplighter_listmgr::{remove, tags, write};
use lamplighter_tools::lmgr_err2str;

use crate::pipeline::{and_not, fs_or_db, is_null, unset, Ctx, DbOp, GcOp, HasStd, Next, Op};
use crate::now;

/// diff_arg_t's apply
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Apply {
    None,
    /// the database, from the filesystem
    Db,
    /// the filesystem, from the database (reverting its changes)
    Fs,
}

/// diff_arg_t
pub struct DiffArg {
    pub mask: AttrMask,
    pub apply: Apply,
    /// RUNFLG_DRY_RUN
    pub dry_run: bool,
    /// the tag of the entries the scan saw (when the database is not
    /// written)
    pub db_tag: Option<String>,
    // (lovea_file and fid_remap_file, for an MDT rebuild, exist only for
    // Lustre before 2.4: not translated)
    /// lamplighter-diff's own pipeline (else the daemon's --diff)
    pub pipeline: bool,
    /// --from-backend (FID builds)
    pub recov_from_backend: bool,
}

/// diff_pipeline's stages
pub const DIFF_STAGE_GET_FID: usize = 0;
pub const DIFF_STAGE_GET_INFO_DB: usize = 1;
pub const DIFF_STAGE_GET_INFO_FS: usize = 2;
pub const DIFF_STAGE_REPORT_DIFF: usize = 3;
pub const DIFF_STAGE_APPLY: usize = 4;
pub const DIFF_STAGE_REPORT_RM: usize = 5;

// (cmd_helpers.c)
/// diffattrs[]: (name, mask, negate)
fn diffattrs() -> Vec<(&'static str, AttrMask, bool)> {
    let m = |i: u32| 1u32 << i;
    let posix = lamplighter_listmgr::schema::POSIX_ATTR_MASK;
    let path = m(ATTR_INDEX_FULLPATH) | m(ATTR_INDEX_PARENT_ID) | m(ATTR_INDEX_NAME);
    let stripe = m(ATTR_INDEX_STRIPE_INFO) | m(ATTR_INDEX_STRIPE_ITEMS);
    let mut all = AttrMask::std(path | posix | m(ATTR_INDEX_LINK) | m(ATTR_INDEX_CREATION_TIME)
        | if cfg!(feature = "lustre") { stripe } else { 0 });
    // (status bit 0 and info bit 0 stand for all statuses and all policies' info)
    all.status = 1;
    all.sm_info = 1;
    let mut status = AttrMask::NULL;
    status.status = 1;
    let mut v = vec![("path", AttrMask::std(path), false), ("posix", AttrMask::std(posix | m(ATTR_INDEX_LINK)), false)];
    if cfg!(feature = "lustre") {
        v.push(("stripe", AttrMask::std(stripe), false));
    }
    v.extend([("all", all, false), ("status", status, false),
        ("notimes", AttrMask::std(m(ATTR_INDEX_LAST_MOD) | m(ATTR_INDEX_LAST_ACCESS) | m(ATTR_INDEX_CREATION_TIME)), true),
        ("noatime", AttrMask::std(m(ATTR_INDEX_LAST_ACCESS)), true)]);
    v
}

/// parse_diff_mask
pub fn parse_diff_mask(arg: &[u8]) -> Result<AttrMask, Vec<u8>> {
    let (mut pos, mut neg) = (AttrMask::NULL, AttrMask::NULL);
    let table = diffattrs();
    let arg = &arg[..arg.len().min(4095)];
    for curr in arg.split(|&c| c == b',').filter(|s| !s.is_empty()) {
        let mut found = false;
        for (name, mask, negate) in &table {
            if lamplighter_config::cvt::eq_nocase(name.as_bytes(), curr) {
                found = true;
                if *negate { neg = neg.or(mask) } else { pos = pos.or(mask) }
            }
        }
        if !found {
            return Err(cat!(b"invalid diff attr '", curr, b"'"));
        }
    }
    Ok(AttrMask { std: pos.std & !neg.std, status: pos.status & !neg.status, sm_info: pos.sm_info & !neg.sm_info })
}

/// translate_all_status_mask: the status bit 0 stands for every status,
/// any status manager attribute bit for all of them
pub fn translate_all_status_mask(reg: &lamplighter_config::smi::Registry, mut mask: AttrMask) -> AttrMask {
    let n_smi = reg.instances.len() as u32;
    let n_attr = reg.attrs.len() as u32;
    let range = |n: u32| if n >= 64 { u64::MAX } else { (1u64 << n) - 1 };
    let gen_status = mask.status & 1;
    let gen_info = mask.sm_info & range(n_attr);
    mask.status &= !gen_status;
    mask.sm_info &= !gen_info;
    if gen_info != 0 {
        mask.sm_info |= range(n_attr);
    }
    if gen_status != 0 {
        mask.status |= range(n_smi) as u32;
    }
    mask
}

/// One line of diff output on stdout
pub(crate) fn out(line: &[u8]) {
    let mut o = std::io::stdout().lock();
    let _ = o.write_all(line);
    let _ = o.write_all(b"\n");
}

fn m(i: u32) -> u32 {
    1u32 << i
}

impl Ctx<'_> {
    pub(crate) fn diff_mask(&self) -> AttrMask {
        self.diff.as_ref().map(|d| d.mask).unwrap_or(AttrMask::NULL)
    }

    pub(crate) fn diff_pipeline(&self) -> bool {
        self.diff.as_ref().is_some_and(|d| d.pipeline)
    }

    fn brief(&self, a: &AttrSet, over: &AttrMask) -> Vec<u8> {
        print_attrs_brief(self.schema, a, over, self.numbers)
    }

    /// The stages of lamplighter-diff's pipeline
    pub(crate) fn diff_run_stage(&self, lmgr: &mut Lmgr, stage: usize, op: &mut Op) -> Next {
        match stage {
            DIFF_STAGE_GET_FID => self.get_fid(op),
            DIFF_STAGE_GET_INFO_DB => self.diff_get_info_db(lmgr, op),
            DIFF_STAGE_GET_INFO_FS => self.diff_get_info_fs(op),
            DIFF_STAGE_REPORT_DIFF => self.diff_report(op),
            DIFF_STAGE_APPLY => {
                self.diff_apply(lmgr, op);
                Next::Remove
            }
            _ => Next::Remove,
        }
    }

    /// EntryProc_get_info_db (diff_pipeline.c)
    fn diff_get_info_db(&self, lmgr: &mut Lmgr, op: &mut Op) -> Next {
        let diff = self.diff_mask();
        let id = op.entry_id.unwrap_or_default();
        let mut status_scope = 0u32;
        matching::add_matching_scopes_mask(&self.log, self.schema, self.pols, &self.fs_path, self.numbers, &id,
            &op.fs_attrs, true, &mut status_scope);
        // the diff attributes, from both sides
        op.db_attr_need = op.db_attr_need.or(&diff);
        op.fs_attr_need = op.fs_attr_need.or(&and_not(&diff, &op.fs_attrs.mask));
        if lamplighter_config::reload::setting::detect_fake_mtime(self.ep.detect_fake_mtime) {
            op.db_attr_need.set_index(ATTR_INDEX_CREATION_TIME);
        }
        let cached = self.attrs_for_status(status_scope, false);
        let fresh = self.attrs_for_status(status_scope, true);
        op.db_attr_need = op.db_attr_need.or(&and_not(&cached, &op.fs_attrs.mask));
        let ty = op.fs_attrs.has(ATTR_INDEX_TYPE).then(|| op.fs_attrs.type_.clone());
        // (C unset dircount for directories here: kept)
        if ty.as_deref() == Some(b"dir") {
            unset(&mut op.db_attr_need, ATTR_INDEX_DIRCOUNT);
        }
        if ty.as_deref().is_some_and(|t| t != b"file") {
            for i in [ATTR_INDEX_STRIPE_INFO, ATTR_INDEX_STRIPE_ITEMS] {
                unset(&mut op.db_attr_need, i);
                unset(&mut op.fs_attr_need, i);
            }
        }
        if let Some(t) = &ty {
            if t == b"symlink" {
                op.db_attr_need.set_index(ATTR_INDEX_LINK);
            } else {
                unset(&mut op.db_attr_need, ATTR_INDEX_LINK);
            }
        }
        if !is_null(&op.db_attr_need) {
            op.db_attrs = AttrSet { mask: op.db_attr_need, ..AttrSet::default() };
            match get::get(lmgr, self.schema, &id, &mut op.db_attrs, self.numbers) {
                Ok(()) => op.db_exists = true,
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
            op.db_exists = get::exists(lmgr, &id) & 1 != 0;
        }
        // the status of every policy whose scope matches
        let mut st = op.fs_attr_need.status;
        matching::add_matching_scopes_mask(&self.log, self.schema, self.pols, &self.fs_path, self.numbers, &id,
            &op.fs_attrs, true, &mut st);
        op.fs_attr_need.status = st;
        op.fs_attr_need = op.fs_attr_need.or(&and_not(&fresh, &op.fs_attrs.mask));
        if !op.db_exists {
            op.db_op = Some(DbOp::Insert);
            if !op.fs_attrs.has(ATTR_INDEX_CREATION_TIME) {
                op.fs_attrs.mask.set_index(ATTR_INDEX_CREATION_TIME);
                op.fs_attrs.creation_time = now() as u64;
            }
            #[cfg(feature = "lustre")]
            if ty.as_deref() == Some(b"file")
                && !(op.fs_attrs.has(ATTR_INDEX_STRIPE_INFO) && op.fs_attrs.has(ATTR_INDEX_STRIPE_ITEMS)) {
                op.fs_attr_need.set_index(ATTR_INDEX_STRIPE_INFO);
                op.fs_attr_need.set_index(ATTR_INDEX_STRIPE_ITEMS);
            }
            if ty.as_deref() == Some(b"symlink") && !op.fs_attrs.has(ATTR_INDEX_LINK) {
                op.fs_attr_need.set_index(ATTR_INDEX_LINK);
            } else {
                unset(&mut op.fs_attr_need, ATTR_INDEX_LINK);
            }
        } else {
            op.db_op = Some(DbOp::Update);
            if diff.has_std(ATTR_INDEX_LINK) {
                if let Some(t) = &ty {
                    #[cfg(feature = "lustre")]
                    let known = fs_or_db(op, ATTR_INDEX_LINK).is_some();
                    // (inodes are recycled: a POSIX link is read again)
                    #[cfg(not(feature = "lustre"))]
                    let known = op.fs_attrs.has(ATTR_INDEX_LINK);
                    if t != b"symlink" || known {
                        unset(&mut op.fs_attr_need, ATTR_INDEX_LINK);
                    } else {
                        op.fs_attr_need.set_index(ATTR_INDEX_LINK);
                    }
                }
            }
            // (the root directory has no parent nor name from the scan)
            if !op.fs_attrs.has(ATTR_INDEX_NAME) {
                op.fs_attr_need.set_index(ATTR_INDEX_NAME);
            }
            if !op.fs_attrs.has(ATTR_INDEX_PARENT_ID) {
                op.fs_attr_need.set_index(ATTR_INDEX_PARENT_ID);
            }
            #[cfg(feature = "lustre")]
            if (diff.std & (m(ATTR_INDEX_STRIPE_INFO) | m(ATTR_INDEX_STRIPE_ITEMS)) != 0
                || self.diff.as_ref().is_some_and(|d| d.apply == Apply::Db))
                && ty.as_deref() == Some(b"file") && self.is_lustre {
                self.check_stripe_info(lmgr, op);
            }
        }
        Next::Stage(DIFF_STAGE_GET_INFO_FS)
    }

    /// EntryProc_get_info_fs (diff_pipeline.c): the standard one, without
    /// what the diff pipeline does not do (project ids, fileclasses), and
    /// with the path of an entry the scan gave none (FID builds)
    fn diff_get_info_fs(&self, op: &mut Op) -> Next {
        #[cfg(feature = "fid")]
        {
            let need = and_not(&op.fs_attr_need, &op.fs_attrs.mask);
            if need.std & (m(ATTR_INDEX_FULLPATH) | m(ATTR_INDEX_NAME) | m(ATTR_INDEX_PARENT_ID)) != 0 {
                let id = op.entry_id.unwrap_or_default();
                let path = self.fs.fid_path(&id);
                if crate::path_check_update(&self.log, &self.fs.mount_point, &id, &path, &mut op.fs_attrs, &need)
                    == crate::PathCheck::Orphan {
                    return Next::Remove;
                }
            }
        }
        match self.get_info_fs(op) {
            Next::Stage(_) => Next::Stage(DIFF_STAGE_REPORT_DIFF),
            n => n,
        }
    }

    /// EntryProc_report_diff: print the differences, keep only what changed
    fn diff_report(&self, op: &mut Op) -> Next {
        let d = self.diff.as_ref().expect("diff");
        let diff = d.mask;
        if op.db_op != Some(DbOp::Insert) {
            unset(&mut op.fs_attrs.mask, ATTR_INDEX_CREATION_TIME);
        }
        let id = op.entry_id.unwrap_or_default();
        if op.db_op == Some(DbOp::Update) {
            let loc = what_diff(self.schema, &op.fs_attrs, &op.db_attrs, self.numbers);
            let mut keep = AttrMask::std(m(ATTR_INDEX_PARENT_ID) | m(ATTR_INDEX_NAME));
            let mut display = and(&diff, &loc);
            if loc.std & (m(ATTR_INDEX_PARENT_ID) | m(ATTR_INDEX_NAME)) != 0 {
                keep.std |= m(ATTR_INDEX_FULLPATH);
                display.std |= m(ATTR_INDEX_FULLPATH);
            }
            keep.std |= m(ATTR_INDEX_MD_UPDATE) | m(ATTR_INDEX_PATH_UPDATE);
            keep_changed(op, &loc, &keep);
            #[cfg(feature = "lustre")]
            if op.db_stripe_ok {
                unset(&mut op.fs_attrs.mask, ATTR_INDEX_STRIPE_INFO);
                unset(&mut op.fs_attrs.mask, ATTR_INDEX_STRIPE_ITEMS);
            }
            if is_null(&op.fs_attrs.mask) {
                op.db_op = Some(DbOp::None);
            } else if !is_null(&and(&loc, &diff)) && !is_null(&display) {
                // (reverting the filesystem: the reverse display)
                let (first, second) = if d.apply == Apply::Fs { (&op.fs_attrs, &op.db_attrs) } else {
                    (&op.db_attrs, &op.fs_attrs)
                };
                out(&cat!(format!("-{} ", id.to_str()).as_bytes(), self.brief(first, &display)));
                out(&cat!(format!("+{} ", id.to_str()).as_bytes(), self.brief(second, &display)));
            }
        } else if !is_null(&diff) && op.db_op == Some(DbOp::Insert) {
            if d.apply == Apply::Fs {
                out(&removed_line(&id, fs_or_db(op, ATTR_INDEX_FULLPATH)));
            } else {
                out(&cat!(format!("++{} ", id.to_str()).as_bytes(), self.brief(&op.fs_attrs, &op.fs_attrs.mask)));
            }
        }
        if d.apply == Apply::Db {
            unset_readonly(&mut op.fs_attrs.mask);
        }
        Next::Stage(DIFF_STAGE_APPLY)
    }

    /// dbop_is_batchable (diff_pipeline.c): only when the database is
    /// written
    pub(crate) fn diff_batchable(&self, first: &Op, next: &Op, full: &mut AttrMask) -> bool {
        let d = self.diff.as_ref().expect("diff");
        if d.apply != Apply::Db || d.dry_run {
            return false;
        }
        if !matches!(first.db_op, Some(DbOp::Insert | DbOp::Update | DbOp::None)) || first.db_op != next.db_op {
            return false;
        }
        if first.db_op == Some(DbOp::None) {
            return true;
        }
        if write::batch_compat(self.schema, full, &next.fs_attrs.mask) {
            *full = full.or(&next.fs_attrs.mask);
            return true;
        }
        false
    }

    /// EntryProc_batch_apply (diff_pipeline.c)
    pub(crate) fn diff_batch_apply(&self, lmgr: &mut Lmgr, ops: &[Op]) {
        self.db_batch_apply(lmgr, ops);
    }

    /// EntryProc_apply (diff_pipeline.c)
    fn diff_apply(&self, lmgr: &mut Lmgr, op: &mut Op) {
        let d = self.diff.as_ref().expect("diff");
        let id = op.entry_id.unwrap_or_default();
        if d.apply == Apply::Db && !d.dry_run {
            self.db_apply(lmgr, op);
        } else if let Some(tag) = &d.db_tag {
            if let Err(rc) = tags::tag_entry(lmgr, tag, &id) {
                self.display(LVL_CRIT, format!("Error {rc} performing database operation: {}.", lmgr_err2str(rc))
                    .as_bytes());
            }
        }
        if d.apply != Apply::Fs {
            return;
        }
        let dry = if d.dry_run { "(dry-run) " } else { "" };
        match op.db_op {
            // in the filesystem, not in the database: removed
            Some(DbOp::Insert) => {
                #[cfg(feature = "fid")]
                if !op.fs_attrs.has(ATTR_INDEX_FULLPATH) && op.fs_attrs.has(ATTR_INDEX_PARENT_ID)
                    && op.fs_attrs.has(ATTR_INDEX_NAME) {
                    op.fs_attrs.fullpath = cat!(self.fs.fid_path(&op.fs_attrs.parent_id), b"/", op.fs_attrs.name);
                    op.fs_attrs.mask.set_index(ATTR_INDEX_FULLPATH);
                }
                if !(op.fs_attrs.has(ATTR_INDEX_TYPE) && op.fs_attrs.has(ATTR_INDEX_FULLPATH)) {
                    self.display(LVL_CRIT, b"Cannot remove entry: type or path is unknown");
                    return;
                }
                let path = lamplighter_config::cstr(&op.fs_attrs.fullpath).to_vec();
                let is_dir = op.fs_attrs.type_ == b"dir";
                let what = if is_dir { "rmdir" } else { "unlink" };
                self.report(&cat!(format!("{dry}{what}(").as_bytes(), path, b")"));
                if !d.dry_run {
                    // (the entry the scan saw, checked in its directory:
                    // another one at the path is left alone)
                    if let Err(e) = crate::restore::remove_checked(&self.log, &id, &op.fs_attrs, &path, is_dir) {
                        self.display(LVL_CRIT, &cat!(format!("{what}(").as_bytes(), path, b") failed: ",
                            crate::strerror(e).as_bytes()));
                    }
                }
            }
            Some(DbOp::Update) => {
                let change = and(&and(&op.db_attrs.mask, &op.fs_attrs.mask), &d.mask);
                let numbers = self.numbers;
                crate::restore::apply_attrs(&self.log, &self.fs, &id, &op.db_attrs, &op.fs_attrs, change, d.dry_run,
                    numbers, &|line: &[u8]| self.report(line));
            }
            _ => {}
        }
    }

    /// DisplayReport
    fn report(&self, msg: &[u8]) {
        lamplighter_config::logs::report(&self.log, msg);
    }

    /// EntryProc_report_rm (diff_pipeline.c): what the scan did not see
    pub(crate) fn diff_report_rm(&self, lmgr: &mut Lmgr, gc: &GcOp, callback: impl FnOnce(&mut Lmgr)) {
        let d = self.diff.as_ref().expect("diff");
        if gc.gc_entries || gc.gc_names {
            if d.apply == Apply::Db && !d.dry_run {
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
                let mut print = |id: &EntryId| out(format!("--{}", id.to_str()).as_bytes());
                let cb: Option<remove::RmCallback> = if is_null(&d.mask) { None } else { Some(&mut print) };
                let r = if self.pols.manage_deleted {
                    remove::mass_soft_remove(lmgr, self.schema, Some(&mut f), now(), cb, self.numbers)
                } else {
                    remove::mass_remove_entries(lmgr, self.schema, Some(&mut f), cb, self.numbers)
                };
                if let Err(rc) = r {
                    self.display(LVL_CRIT, format!("Error: ListMgr MassRemove operation failed with code {rc}.")
                        .as_bytes());
                }
            } else if let Some(tag) = &d.db_tag {
                // the untagged entries: likely removed from the filesystem
                let all = AttrMask { std: !0, status: !0, sm_info: !0 };
                let mask = if d.apply == Apply::Fs { all } else { AttrMask::std(m(ATTR_INDEX_FULLPATH)) };
                match tags::list_untagged(lmgr, tag, None, mask) {
                    Err(_) => self.display(LVL_CRIT, b"Error: ListMgr_ListUntagged operation failed."),
                    Ok(mut it) => {
                        let mut found = Vec::new();
                        while let Ok(Some((id, attrs))) = it.next(lmgr, self.schema, self.numbers) {
                            found.push((id, attrs));
                        }
                        drop(it);
                        for (id, attrs) in found {
                            if d.apply == Apply::Fs {
                                out(&cat!(format!("++{} ", id.to_str()).as_bytes(),
                                    self.brief(&attrs, &AttrMask::NULL)));
                                let dry = if d.dry_run { "(dry-run) " } else { "" };
                                if d.recov_from_backend {
                                    // (C's recovery from the backend was never
                                    // written: it always fails, RS_ERROR. Its
                                    // cleanup then removed whatever was at the
                                    // path, which it had not created: C bug
                                    // fixed, nothing is removed)
                                    self.report(&cat!(format!("{dry}recover(").as_bytes(),
                                        lamplighter_config::cstr(&attrs.fullpath), b")"));
                                    if !d.dry_run {
                                        self.display(LVL_CRIT, &cat!(b"Failed to restore entry '",
                                            lamplighter_config::cstr(&attrs.fullpath), b"' (status=5)"));
                                    }
                                } else {
                                    self.report(&cat!(format!("{dry}create(").as_bytes(),
                                        lamplighter_config::cstr(&attrs.fullpath), b")"));
                                    if !d.dry_run {
                                        self.std_recover(lmgr, &id, &attrs);
                                    }
                                }
                            } else {
                                out(&removed_line(&id, attrs.has(ATTR_INDEX_FULLPATH).then_some(&attrs)));
                            }
                        }
                    }
                }
                if let Err(rc) = tags::destroy_tag(lmgr, tag) {
                    self.display(LVL_CRIT, format!("Error: ListMgr_DestroyTag operation failed (rc={rc})").as_bytes());
                }
            }
        }
        // (always: it unblocks the scan)
        callback(lmgr);
        lmgr.force_commit = false;
    }

    /// std_recover: the entry created again from what the database knows,
    /// then the database given its new id
    fn std_recover(&self, lmgr: &mut Lmgr, id: &EntryId, old: &AttrSet) {
        let path = lamplighter_config::cstr(&old.fullpath).to_vec();
        let cleanup = |log: &lamplighter_config::logs::LogState| {
            let p = std::ffi::CString::new(path.clone()).unwrap_or_default();
            // SAFETY: a NUL-terminated path
            let rc = unsafe { if old.type_ == b"dir" { libc::rmdir(p.as_ptr()) } else { libc::unlink(p.as_ptr()) } };
            if rc != 0 {
                lamplighter_config::logs::display(log, lamplighter_config::logs::LVL_EVENT, crate::ENTRYPROC_TAG,
                    format!("cleanup: unlink/rmdir failed: {}", crate::strerror(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))).as_bytes());
            }
        };
        let (new_id, mut new_attrs) = match crate::restore::create_from_attrs(&self.log, &self.fs_path, &self.fs, old, false, false,
            self.numbers) {
            Ok(r) => r,
            Err(rc) => {
                self.display(LVL_CRIT, &cat!(b"Failed to create entry '", path.as_slice(),
                    format!("' (status={rc})").as_bytes()));
                cleanup(&self.log);
                return;
            }
        };
        unset_readonly(&mut new_attrs.mask);
        if write::replace(lmgr, self.schema, id, old, &new_id, &new_attrs, true, true, self.numbers).is_err() {
            self.display(LVL_CRIT, &cat!(format!("Failed to replace entry {} with {} (", id.to_str(),
                new_id.to_str()).as_bytes(), lamplighter_config::cstr(&new_attrs.fullpath), b") in DB."));
            cleanup(&self.log);
        }
    }

    // --- the daemon's --diff (std_pipeline.c) ----------------------------------------

    /// EntryProc_pre_apply's display: an update's changes in the diff
    /// mask, a new entry, a removed one
    pub(crate) fn pre_apply_diff(&self, op: &Op, loc: Option<(&AttrMask, &AttrMask)>) {
        let diff = self.diff_mask();
        if is_null(&diff) {
            return;
        }
        let id = op.entry_id.unwrap_or_default();
        match op.db_op {
            Some(DbOp::Update) | Some(DbOp::None) if loc.is_some() => {
                let (loc, display) = loc.expect("update");
                if op.db_op == Some(DbOp::None) || is_null(&and(loc, &diff)) {
                    return;
                }
                let shown = |a: &AttrSet| if is_null(display) { Vec::new() } else { self.brief(a, display) };
                out(&cat!(format!("-{} ", id.to_str()).as_bytes(), shown(&op.db_attrs)));
                out(&cat!(format!("+{} ", id.to_str()).as_bytes(), self.brief(&op.fs_attrs, display)));
            }
            Some(DbOp::Insert) => {
                let mask = and(&op.fs_attrs.mask, &diff);
                out(&cat!(format!("++{} ", id.to_str()).as_bytes(), self.brief(&op.fs_attrs, &mask)));
            }
            Some(DbOp::RemoveLast | DbOp::RemoveOne | DbOp::SoftRemove) => {
                out(&removed_line(&id, fs_or_db(op, ATTR_INDEX_FULLPATH)));
            }
            _ => {}
        }
    }
}

/// "--<id> path=..." or "--<id>"
fn removed_line(id: &EntryId, a: Option<&AttrSet>) -> Vec<u8> {
    match a {
        Some(a) => cat!(format!("--{} path=", id.to_str()).as_bytes(), lamplighter_config::cstr(&a.fullpath)),
        None => format!("--{}", id.to_str()).into_bytes(),
    }
}

fn and(a: &AttrMask, b: &AttrMask) -> AttrMask {
    AttrMask { std: a.std & b.std, status: a.status & b.status, sm_info: a.sm_info & b.sm_info }
}

/// Keep the filesystem's attributes that changed, those to keep, and those
/// the database did not have
fn keep_changed(op: &mut Op, loc: &AttrMask, keep: &AttrMask) {
    let tmp = loc.or(keep);
    let db = op.db_attrs.mask;
    let tmp = AttrMask { std: tmp.std | !db.std, status: tmp.status | !db.status, sm_info: tmp.sm_info | !db.sm_info };
    op.fs_attrs.mask = and(&op.fs_attrs.mask, &tmp);
}

/// attr_mask_unset_readonly
pub fn unset_readonly(mask: &mut AttrMask) {
    for i in 0..32 {
        if is_read_only_field(i) {
            unset(mask, i);
        }
    }
}
