// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/modules/modeguard.c (modeguard_status),
// src/modules/lhsm.c (the Lustre/HSM status, its changelog callback and
// softrm filter) and src/modules/mod_internal.h (set_status_attr,
// set_*_info) (Copyright (C) 2017 Board of Trustees, Leland Stanford Jr.
// University, and CEA/DAM, CeCILL-C).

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

/// smi_init_all: the status managers' init functions (lhsm's prepares its
/// actions' parameters, which no scan uses: only what it logs); 0, or the
/// first error
pub fn smi_init_all(log: &LogState, reg: &lamplighter_config::smi::Registry) -> i32 {
    for smi in &reg.instances {
        if smi.sm.name != "lhsm" {
            continue;
        }
        logs::display(log, lamplighter_config::logs::LVL_VERB, "smi_init", &lamplighter_config::cat!(
            b"Status manager ", smi.instance_name, b" successfully initialized"));
    }
    0
}

/// set_sm_info: the status manager's info attribute `i`, as its column's
/// text
// (lhsm's, then backup's: unused in a build without them)
#[cfg_attr(not(feature = "lhsm"), allow(dead_code))]
fn set_info(smi: &SmInstance, attrs: &mut AttrSet, i: u32, v: Vec<u8>) {
    let k = (smi.sm_info_offset + i) as usize;
    if attrs.sm_info.len() <= k {
        attrs.sm_info.resize(k + 1, None);
    }
    attrs.sm_info[k] = Some(v);
    attrs.mask.set_index(lamplighter_config::attrs::ATTR_INDEX_FLG_SMINFO | k as u32);
}

/// set_uint_info
// (lhsm's, then backup's: unused in a build without them)
#[cfg_attr(not(feature = "lhsm"), allow(dead_code))]
fn set_uint_info(smi: &SmInstance, attrs: &mut AttrSet, i: u32, v: u32) {
    set_info(smi, attrs, i, v.to_string().into_bytes());
}

/// set_bool_info
// (lhsm's, then backup's: unused in a build without them)
#[cfg_attr(not(feature = "lhsm"), allow(dead_code))]
fn set_bool_info(smi: &SmInstance, attrs: &mut AttrSet, i: u32, v: bool) {
    set_info(smi, attrs, i, if v { b"1".to_vec() } else { b"0".to_vec() });
}

/// The entry's status for this status manager, if it is known
// (lhsm's, then backup's: unused in a build without them)
#[cfg_attr(not(feature = "lhsm"), allow(dead_code))]
fn status_of<'x>(smi: &SmInstance, attrs: &'x AttrSet) -> Option<&'x [u8]> {
    let k = smi.smi_index as usize;
    if attrs.mask.status & (1 << k) == 0 {
        return None;
    }
    Some(attrs.status.get(k).and_then(|s| s.as_deref()).map(lamplighter_config::cstr).unwrap_or(b""))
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
/// (`path`: the entry's, by FID in Lustre builds)
pub fn get_status(log: &LogState, smi: &SmInstance, cfg: &SmConfig, id: &EntryId, path: &[u8], attrs_in: &AttrSet,
                  changed: &mut AttrSet) -> i32 {
    let _ = path;
    match (smi.sm.name, cfg) {
        ("modeguard", SmConfig::Modeguard { set_mask, clear_mask }) =>
            modeguard_status(log, smi, *set_mask, *clear_mask, id, attrs_in, changed),
        #[cfg(feature = "lhsm")]
        ("lhsm", SmConfig::Lhsm { .. }) => lhsm::status(log, smi, cfg, id, path, attrs_in, changed),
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

/// The status managers with a changelog callback
pub fn has_changelog_cb(smi: &SmInstance) -> bool {
    matches!(smi.sm.name, "modeguard" | "lhsm" | "backup")
}

/// What a changelog callback works with: the record, the entry, its
/// attributes from the database (`attrs`) and those being refreshed
#[cfg(feature = "changelogs")]
pub struct ClCtx<'x> {
    pub log: &'x LogState,
    pub cfg: &'x SmConfig,
    pub rec: &'x crate::chglog::ClRec,
    pub id: &'x EntryId,
    /// the entry's path by FID
    pub path: &'x [u8],
    pub attrs: &'x AttrSet,
}

/// smi->sm->changelog_cb: 0 or an error; `getit` asks for the status
#[cfg(feature = "changelogs")]
pub fn changelog_cb(smi: &SmInstance, c: &ClCtx, refreshed: &mut AttrSet, getit: &mut bool,
                    action: &mut ProcAction) -> i32 {
    use crate::chglog::{CL_CREATE, CL_MKDIR, CL_SETATTR};
    let _ = (&refreshed, &action);
    match smi.sm.name {
        // object creation or setattr (chmod) events
        "modeguard" => {
            if matches!(c.rec.type_, CL_MKDIR | CL_CREATE | CL_SETATTR) {
                *getit = true;
            }
            0
        }
        #[cfg(feature = "lhsm")]
        "lhsm" => lhsm::cl_cb(smi, c, refreshed, getit, action),
        other => unimplemented!("the {other} status manager's changelog callback (stage 5c, step 4)"),
    }
}

/// run_all_cl_cb: the callbacks of the status managers whose policies'
/// scopes the entry is in; the action with the highest priority
#[cfg(feature = "changelogs")]
#[allow(clippy::too_many_arguments)]
pub fn run_all_cl_cb(log: &LogState, reg: &lamplighter_config::smi::Registry, cfgs: &[SmConfig],
                     rec: &crate::chglog::ClRec, id: &EntryId, path: &[u8], attrs: &AttrSet, refreshed: &mut AttrSet,
                     status_need: &mut u32, status_mask: u32, rec_action: &mut ProcAction) -> i32 {
    let mut err_max = 0;
    *rec_action = ProcAction::None;
    for (i, smi) in reg.instances.iter().enumerate() {
        if !has_changelog_cb(smi) || status_mask & (1 << i) == 0 {
            continue;
        }
        let (mut getstatus, mut curr) = (false, ProcAction::None);
        let cfg = cfgs.get(i).unwrap_or(&SmConfig::None);
        let c = ClCtx { log, cfg, rec, id, path, attrs };
        let rc = changelog_cb(smi, &c, refreshed, &mut getstatus, &mut curr);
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

/// match_all_softrm_filters: what to do with a deleted entry (the
/// highest priority of the deletion-managing status managers' answers)
pub fn match_all_softrm_filters(log: &LogState, reg: &lamplighter_config::smi::Registry, id: &EntryId,
                                attrs: &AttrSet) -> ProcAction {
    let mut pa = ProcAction::RmAll;
    for smi in reg.instances.iter().filter(|s| manage_deleted(s)) {
        let curr = softrm_filter(log, smi, id, attrs);
        if curr > pa {
            pa = curr;
        }
    }
    pa
}

/// smi->sm->softrm_filter_func
fn softrm_filter(log: &LogState, smi: &SmInstance, id: &EntryId, attrs: &AttrSet) -> ProcAction {
    let _ = (log, id, attrs);
    match smi.sm.name {
        #[cfg(feature = "lhsm")]
        "lhsm" => lhsm::softrm_filter(log, smi, id, attrs),
        other => unimplemented!("the {other} status manager's softrm filter (stage 5c, step 4)"),
    }
}

/// The Lustre/HSM status manager (lhsm.c)
#[cfg(feature = "lhsm")]
mod lhsm {
    use super::*;
    use lamplighter_config::attrs::ATTR_INDEX_TYPE;
    use std::ffi::CString;

    const TAG: &str = "lhsm";
    const DEFAULT_ARCHIVE_ID: u32 = 0;
    const UUID_XATTR_STRLEN: usize = 36;
    // hsm_status_t, as lhsm_status_list
    const NEW: &str = "new";
    const MODIFIED: &str = "modified";
    const RESTORE_RUNNING: &str = "retrieving";
    const ARCHIVE_RUNNING: &str = "archiving";
    const SYNCHRO: &str = "synchro";
    const RELEASED: &str = "released";
    // lhsm_info_e
    const ATTR_ARCHIVE_ID: u32 = 0;
    const ATTR_NO_RELEASE: u32 = 1;
    const ATTR_NO_ARCHIVE: u32 = 2;
    const ATTR_LAST_ARCHIVE: u32 = 3;
    const ATTR_LAST_RESTORE: u32 = 4;
    const ATTR_UUID: u32 = 5;
    // enum hsm_states, enum hsm_user_action
    const HS_EXISTS: u32 = 0x1;
    const HS_DIRTY: u32 = 0x2;
    const HS_RELEASED: u32 = 0x4;
    const HS_ARCHIVED: u32 = 0x8;
    const HS_NORELEASE: u32 = 0x10;
    const HS_NOARCHIVE: u32 = 0x20;
    const HS_LOST: u32 = 0x40;
    /// HSM_FLAGS_MASK: HSM_USER_MASK | HSM_STATUS_MASK
    const HSM_FLAGS_MASK: u32 = HS_NORELEASE | HS_NOARCHIVE | HS_DIRTY | HS_EXISTS | HS_LOST | HS_RELEASED
        | HS_ARCHIVED;
    const HUA_ARCHIVE: u32 = 10;
    const HUA_RESTORE: u32 = 11;
    const HUA_RELEASE: u32 = 12;
    const HUA_REMOVE: u32 = 13;

    /// struct hsm_user_state (without the extended info)
    #[repr(C)]
    #[derive(Default)]
    struct HsmUserState {
        states: u32,
        archive_id: u32,
        in_progress_state: u32,
        in_progress_action: u32,
        extent_offset: u64,
        extent_length: u64,
    }

    extern "C" {
        fn llapi_hsm_state_get(path: *const libc::c_char, hus: *mut HsmUserState) -> libc::c_int;
    }

    fn uuid_xattr(cfg: &SmConfig) -> (&[u8], bool) {
        match cfg {
            SmConfig::Lhsm { uuid_xattr, strict_uuid, .. } => (lamplighter_config::cstr(uuid_xattr), *strict_uuid),
            _ => (b"", true),
        }
    }

    /// get_uuid: the entry's UUID from its xattr, or an errno
    fn get_uuid(log: &LogState, cfg: &SmConfig, id: &EntryId, path: &[u8]) -> Result<Vec<u8>, i32> {
        let (name, strict) = uuid_xattr(cfg);
        let (Ok(p), Ok(n)) = (CString::new(path), CString::new(name)) else { return Err(libc::EINVAL) };
        let mut buf = [0u8; UUID_XATTR_STRLEN + 1];
        // SAFETY: C strings and our buffer
        let rc = unsafe { libc::lgetxattr(p.as_ptr(), n.as_ptr(), buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        let fid = id.to_str();
        let fid = fid.trim_start_matches('[').trim_end_matches(']');
        if rc == -1 {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if e != libc::ENODATA {
                logs::display(log, LVL_MAJOR, TAG, format!("Cannot get UUID for fid {fid} : {}", crate::strerror(e))
                    .as_bytes());
            }
            return Err(e);
        }
        let rc = rc as usize;
        if rc > UUID_XATTR_STRLEN {
            logs::display(log, LVL_MAJOR, TAG, format!("UUID size {rc} is too large for fid {fid}").as_bytes());
            return Err(libc::EMSGSIZE);
        } else if strict && rc < UUID_XATTR_STRLEN {
            logs::display(log, LVL_MAJOR, TAG, format!("UUID size is too small ({rc}) for fid {fid}. It must be \
                exactly {UUID_XATTR_STRLEN} bytes long (or specify 'strict_uuid = no' in the configuration).")
                .as_bytes());
            return Err(libc::EINVAL);
        }
        Ok(buf[..rc].to_vec())
    }

    /// set_uuid_info: the UUID, if the entry has one
    fn set_uuid_info(log: &LogState, smi: &SmInstance, cfg: &SmConfig, id: &EntryId, path: &[u8],
                     refreshed: &mut AttrSet) {
        if let Ok(u) = get_uuid(log, cfg, id, path) {
            set_info(smi, refreshed, ATTR_UUID, u);
        }
    }

    fn has_uuid(cfg: &SmConfig) -> bool {
        !uuid_xattr(cfg).0.is_empty()
    }

    /// lhsm_get_status: (status, no_release, no_archive, archive_id), or
    /// an error (negative from Lustre, EINVAL for unknown flags)
    fn get_hsm_status(log: &LogState, path: &[u8]) -> Result<(&'static str, bool, bool, u32), i32> {
        let Ok(p) = CString::new(path) else { return Err(-libc::EINVAL) };
        let mut hus = HsmUserState::default();
        // SAFETY: a C string and our struct (the extended info is not asked)
        let rc = unsafe { llapi_hsm_state_get(p.as_ptr(), &mut hus) };
        if rc != 0 && rc != -libc::ENOENT && rc != -libc::ESTALE {
            logs::display(log, LVL_DEBUG, TAG, &lamplighter_config::cat!(b"llapi_hsm_state_get(", path,
                format!(")={rc}").as_bytes()));
        }
        if rc != 0 {
            return Err(rc);
        }
        let archive_id = hus.archive_id;
        let no_release = hus.states & HS_NORELEASE != 0;
        let no_archive = hus.states & HS_NOARCHIVE != 0;
        let states = hus.states & !(HS_NORELEASE | HS_NOARCHIVE);
        let ok = |st: &'static str| Ok((st, no_release, no_archive, archive_id));
        match hus.in_progress_action {
            HUA_ARCHIVE => return ok(ARCHIVE_RUNNING),
            HUA_RESTORE => return ok(RESTORE_RUNNING),
            HUA_RELEASE => logs::display(log, LVL_DEBUG, TAG, &lamplighter_config::cat!(b"Entry ", path,
                b" is being released")),
            HUA_REMOVE => logs::display(log, LVL_DEBUG, TAG, &lamplighter_config::cat!(b"Entry ", path,
                b" is being removed")),
            _ => {}
        }
        if states & HSM_FLAGS_MASK == 0 {
            ok(NEW)
        } else if states & HS_DIRTY != 0 {
            ok(MODIFIED)
        } else if states & HS_ARCHIVED != 0 {
            ok(if states & HS_RELEASED != 0 { RELEASED } else { SYNCHRO })
        } else if states & HS_EXISTS != 0 {
            ok(MODIFIED)
        } else {
            logs::display(log, LVL_MAJOR, TAG, &lamplighter_config::cat!(b"Entry ", path,
                format!(" has inconsistent or unknown HSM flags {}", if states == 0 { "0".to_string() }
                    else { format!("0X{states:X}") }).as_bytes()));
            Err(libc::EINVAL)
        }
    }

    /// lhsm_status
    pub(super) fn status(log: &LogState, smi: &SmInstance, cfg: &SmConfig, id: &EntryId, path: &[u8],
                         attrs: &AttrSet, refreshed: &mut AttrSet) -> i32 {
        // not a file: no status
        let clean = |refreshed: &mut AttrSet, rc: i32| {
            let k = smi.smi_index as usize;
            if let Some(s) = refreshed.status.get_mut(k) {
                *s = None;
            }
            refreshed.mask.status &= !(1 << k);
            rc
        };
        if attrs.has(ATTR_INDEX_TYPE) && attrs.type_ != b"file" {
            return clean(refreshed, 0);
        }
        let (st, no_release, no_archive, archive_id) = match get_hsm_status(log, path) {
            Ok(r) => r,
            Err(rc) => return clean(refreshed, rc),
        };
        set_status_attr(smi, refreshed, st);
        set_uint_info(smi, refreshed, ATTR_ARCHIVE_ID, archive_id);
        if has_uuid(cfg) {
            set_uuid_info(log, smi, cfg, id, path, refreshed);
        }
        set_bool_info(smi, refreshed, ATTR_NO_ARCHIVE, no_archive);
        set_bool_info(smi, refreshed, ATTR_NO_RELEASE, no_release);
        let _ = DEFAULT_ARCHIVE_ID;
        0
    }

    /// CLF_GET_BITS(flags, h, l) (on 16 bits)
    fn bits(flags: u16, h: u32, l: u32) -> u32 {
        (((flags as u32) << (15 - h)) & 0xFFFF) >> (15 - h + l)
    }

    /// lhsm_cl_cb
    #[cfg(feature = "changelogs")]
    pub(super) fn cl_cb(smi: &SmInstance, c: &ClCtx, refreshed: &mut AttrSet, getit: &mut bool,
                        action: &mut ProcAction) -> i32 {
        use crate::chglog::*;
        const HE_ARCHIVE: u32 = 0;
        const HE_RESTORE: u32 = 1;
        const HE_CANCEL: u32 = 2;
        const HE_RELEASE: u32 = 3;
        const HE_REMOVE: u32 = 4;
        const HE_STATE: u32 = 5;
        const CLF_HSM_DIRTY: u32 = 1;
        let rec = c.rec;
        let flags = rec.flags;
        let (event, error, hflags) = (bits(flags, 9, 7), bits(flags, 6, 0), bits(flags, 11, 10));
        let set = |refreshed: &mut AttrSet, st: &str| {
            set_status_attr(smi, refreshed, st);
        };
        match rec.type_ {
            CL_CREATE => {
                // a new file is new (unless its status is already known)
                if status_of(smi, c.attrs).is_none() {
                    set(refreshed, NEW);
                    *getit = false;
                }
                // never archived or restored, no flag set
                set_uint_info(smi, refreshed, ATTR_LAST_ARCHIVE, 0);
                set_uint_info(smi, refreshed, ATTR_LAST_RESTORE, 0);
                set_bool_info(smi, refreshed, ATTR_NO_ARCHIVE, false);
                set_bool_info(smi, refreshed, ATTR_NO_RELEASE, false);
            }
            // no status for directories
            CL_MKDIR | CL_RMDIR => *getit = false,
            CL_HSM => match event {
                HE_ARCHIVE => {
                    if error == 0 {
                        set_uint_info(smi, refreshed, ATTR_LAST_ARCHIVE, cltime2sec(rec.time) as u32);
                        if has_uuid(c.cfg) {
                            set_uuid_info(c.log, smi, c.cfg, c.id, c.path, refreshed);
                        }
                        // the archive id is not in the record
                        *getit = true;
                    } else if hflags & CLF_HSM_DIRTY != 0 {
                        set(refreshed, MODIFIED);
                        *getit = false;
                    } else {
                        *getit = true;
                    }
                }
                HE_RESTORE => {
                    if error == 0 {
                        set_uint_info(smi, refreshed, ATTR_LAST_RESTORE, cltime2sec(rec.time) as u32);
                        set(refreshed, SYNCHRO);
                    } else {
                        set(refreshed, RELEASED);
                    }
                    *getit = false;
                }
                HE_RELEASE => {
                    if error != 0 {
                        logs::display(c.log, lamplighter_config::logs::LVL_CRIT, TAG,
                            format!("ERROR: Unexpected HSM release event with error {error}").as_bytes());
                        *getit = true;
                    } else {
                        set(refreshed, RELEASED);
                        *getit = false;
                    }
                }
                HE_STATE => {
                    if hflags & CLF_HSM_DIRTY != 0 {
                        set(refreshed, MODIFIED);
                        *getit = false;
                    } else {
                        *getit = true;
                    }
                }
                HE_REMOVE | HE_CANCEL => *getit = true,
                _ => {
                    logs::display(c.log, lamplighter_config::logs::LVL_CRIT, TAG, format!("ERROR: unknown HSM \
                        event: bitfield={}, event={event}", crate::chglog::alt_hex(flags as u64)).as_bytes());
                    return libc::EINVAL;
                }
            },
            CL_MTIME | CL_TRUNC | CL_CLOSE => {
                // probably modified, unless already 'new' or 'modified'
                let st = status_of(smi, c.attrs);
                if st.map_or(true, |s| s != NEW.as_bytes() && s != MODIFIED.as_bytes()) {
                    logs::display(c.log, LVL_DEBUG, TAG, &lamplighter_config::cat!(b"Getstatus needed because this \
                        is a ", type2str(rec.type_).as_bytes(), b" event and status is not already 'modified' or \
                        'new': status=", st.unwrap_or(b"<not set>")));
                    *getit = true;
                }
            }
            CL_UNLINK if flags as u32 & CLF_UNLINK_LAST as u32 != 0 => {
                // something to clean in the backend: always SOFT_RM
                *action = if flags as u32 & CLF_UNLINK_HSM_EXISTS as u32 != 0 {
                    ProcAction::SoftrmAlways
                } else {
                    ProcAction::RmAll
                };
            }
            _ => {}
        }
        0
    }

    /// lhsm_softrm_filter
    pub(super) fn softrm_filter(log: &LogState, smi: &SmInstance, id: &EntryId, attrs: &AttrSet) -> ProcAction {
        if attrs.has(ATTR_INDEX_TYPE) && attrs.type_ != b"file" {
            logs::display(log, lamplighter_config::logs::LVL_FULL, TAG, b"Removing non-file entry (no rm in backend)");
            return ProcAction::RmAll;
        } else if status_of(smi, attrs) == Some(NEW.as_bytes()) {
            logs::display(log, LVL_DEBUG, TAG, format!("Removing 'new' entry ({}): no remove in backend",
                id.to_str()).as_bytes());
            return ProcAction::RmAll;
        }
        // in doubt, SOFT_RM: at worst, a useless hsm_rm
        ProcAction::SoftrmAlways
    }
}
