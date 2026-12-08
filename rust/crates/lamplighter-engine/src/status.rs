// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/modules/modeguard.c (modeguard_status)
// and src/modules/mod_internal.h (set_status_attr) (Copyright (C) 2017
// Board of Trustees, Leland Stanford Jr. University, and CEA/DAM,
// CeCILL-C).

//! The status managers' get_status functions, which the pipeline calls
//! during a scan (GET_INFO_FS) for the entries in their policies' scopes.

use lamplighter_config::attrs::{ATTR_INDEX_FLG_STATUS, ATTR_INDEX_MODE};
use lamplighter_config::logs::{self, LogState, LVL_DEBUG, LVL_MAJOR};
use lamplighter_config::smcfg::SmConfig;
use lamplighter_config::smi::Smi as SmInstance;
use lamplighter_listmgr::attrset::AttrSet;
use lamplighter_listmgr::fsinfo::EntryId;

/// Whether the status manager has a get_status function.
pub fn has_get_status(smi: &SmInstance) -> bool {
    matches!(smi.sm.name, "modeguard" | "backup" | "lhsm")
}

/// set_status_attr
fn set_status_attr(smi: &SmInstance, attrs: &mut AttrSet, st: &str) -> i32 {
    let k = smi.smi_index as usize;
    if attrs.status.len() <= k {
        attrs.status.resize(k + 1, None);
    }
    attrs.status[k] = Some(st.as_bytes().to_vec());
    attrs.mask.set_index(ATTR_INDEX_FLG_STATUS | smi.smi_index);
    0
}

/// smi->sm->get_status_func: 0, or a negative errno.
pub fn get_status(log: &LogState, smi: &SmInstance, cfg: &SmConfig, id: &EntryId, attrs_in: &AttrSet,
                  changed: &mut AttrSet) -> i32 {
    match (smi.sm.name, cfg) {
        ("modeguard", SmConfig::Modeguard { set_mask, clear_mask }) =>
            modeguard_status(log, smi, *set_mask, *clear_mask, id, attrs_in, changed),
        _ => unreachable!("status manager '{}' has no get_status function here", smi.sm.name),
    }
}

/// modeguard_status
fn modeguard_status(log: &LogState, smi: &SmInstance, set_mask: u32, clear_mask: u32, id: &EntryId,
                    attrs_in: &AttrSet, changed: &mut AttrSet) -> i32 {
    const TAG: &str = "modeguard";
    if !attrs_in.has(ATTR_INDEX_MODE) {
        logs::display(log, LVL_MAJOR, TAG,
            format!("{}: missing 'mode' attr for checking entry status", id.to_str()).as_bytes());
        return -libc::EINVAL;
    }
    let mode = attrs_in.mode;
    logs::display(log, LVL_DEBUG, TAG, &lamplighter_config::cat!(b"status path=",
        lamplighter_config::cstr(&attrs_in.fullpath), format!(" mode={mode:o}").as_bytes()));
    // (mode_t arithmetic: the masks are stored as mode_t)
    let st = if mode & set_mask == set_mask && mode & clear_mask == 0 { "ok" } else { "invalid" };
    set_status_attr(smi, changed, st)
}

// --- changelog records (stage 5c) -------------------------------------------
// Translated from Robinhood's src/policies/status_manager.c (run_all_cl_cb,
// match_all_softrm_filters) and the modules' changelog callbacks.

/// proc_action_e, by priority
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProcAction {
    None = 0,
    RmAll = 1,
    SoftrmIfExists = 2,
    SoftrmAlways = 3,
}

/// smi_manage_deleted
pub fn manage_deleted(smi: &SmInstance) -> bool {
    smi.sm.flags & lamplighter_config::smi::SM_DELETED != 0
}

/// sm_softrm_mask: what the deletion-managing status managers' filters need
pub fn softrm_mask(reg: &lamplighter_config::smi::Registry) -> lamplighter_config::attrs::AttrMask {
    let mut all = lamplighter_config::attrs::AttrMask::NULL;
    for smi in reg.instances.iter().filter(|s| manage_deleted(s)) {
        all = all.or(&smi.softrm_filter_mask);
    }
    all
}

/// The changelog callbacks this code has: modeguard's. (Lustre/HSM's and
/// backup's come with their status managers, doc/RUST-PLAN.md.)
pub fn has_changelog_cb(smi: &SmInstance) -> bool {
    matches!(smi.sm.name, "modeguard" | "lhsm" | "backup")
}

/// smi->sm->changelog_cb: 0 or an error; `getit` asks for the status
#[cfg(feature = "changelogs")]
pub fn changelog_cb(smi: &SmInstance, rec: &crate::chglog::ClRec, getit: &mut bool, _action: &mut ProcAction) -> i32 {
    use crate::chglog::{CL_CREATE, CL_MKDIR, CL_SETATTR};
    match smi.sm.name {
        // object creation or setattr (chmod) events
        "modeguard" => {
            if matches!(rec.type_, CL_MKDIR | CL_CREATE | CL_SETATTR) {
                *getit = true;
            }
            0
        }
        other => unimplemented!("the {other} status manager's changelog callback (stage 5c, step 4)"),
    }
}

/// run_all_cl_cb: the callbacks of the status managers whose policies'
/// scopes the entry is in; the action with the highest priority
#[cfg(feature = "changelogs")]
pub fn run_all_cl_cb(log: &LogState, reg: &lamplighter_config::smi::Registry, rec: &crate::chglog::ClRec,
                     status_need: &mut u32, status_mask: u32, rec_action: &mut ProcAction) -> i32 {
    let mut err_max = 0;
    *rec_action = ProcAction::None;
    for (i, smi) in reg.instances.iter().enumerate() {
        if !has_changelog_cb(smi) || status_mask & (1 << i) == 0 {
            continue;
        }
        let (mut getstatus, mut curr) = (false, ProcAction::None);
        let rc = changelog_cb(smi, rec, &mut getstatus, &mut curr);
        logs::display(log, LVL_DEBUG, "run_all_cl_cb", &lamplighter_config::cat!(b"changelog callback for status \
            manager '", smi.instance_name, format!("' => rc={rc}, action={}", curr as i32).as_bytes()));
        if err_max == 0 || rc > err_max {
            err_max = rc;
        }
        if rc == 0 {
            if getstatus {
                *status_need |= 1 << i;
            }
            if curr > *rec_action {
                *rec_action = curr;
            }
        }
    }
    err_max
}

/// match_all_softrm_filters: what to do with a deleted entry
pub fn match_all_softrm_filters(reg: &lamplighter_config::smi::Registry) -> ProcAction {
    let pa = ProcAction::RmAll;
    for smi in reg.instances.iter().filter(|s| manage_deleted(s)) {
        unimplemented!("the {} status manager's softrm filter (stage 5c, step 4)", smi.sm.name);
    }
    pa
}
