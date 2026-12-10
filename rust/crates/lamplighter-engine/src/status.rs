// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/modules/modeguard.c (modeguard_status),
// src/modules/lhsm.c (the Lustre/HSM status, its changelog callback and
// softrm filter), src/modules/backup.c (the same for the backup status
// manager, without shook), src/policies/status_manager.c (smi_init_all)
// and src/modules/mod_internal.h (set_status_attr, set_*_info) (Copyright (C) 2017 Board of Trustees, Leland Stanford Jr.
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
pub fn smi_init_all(log: &LogState, reg: &lamplighter_config::smi::Registry, cfgs: &[SmConfig]) -> i32 {
    for (i, smi) in reg.instances.iter().enumerate() {
        let rc = match smi.sm.name {
            "lhsm" => 0,
            #[cfg(all(feature = "lustre", feature = "fid"))]
            "backup" => backup::init(log, cfgs.get(i).unwrap_or(&SmConfig::None)),
            _ => continue,
        };
        let _ = (i, cfgs);
        if rc != 0 {
            logs::display(log, lamplighter_config::logs::LVL_CRIT, "smi_init", &lamplighter_config::cat!(
                b"Failed to initialize status manager ", smi.instance_name, format!(": error={rc}").as_bytes()));
            return rc;
        }
        logs::display(log, lamplighter_config::logs::LVL_VERB, "smi_init", &lamplighter_config::cat!(
            b"Status manager ", smi.instance_name, b" successfully initialized"));
    }
    0
}

/// set_sm_info: the status manager's info attribute `i`, as its column's
/// text
pub(crate) fn set_info(smi: &SmInstance, attrs: &mut AttrSet, i: u32, v: Vec<u8>) {
    let k = (smi.sm_info_offset + i) as usize;
    if attrs.sm_info.len() <= k {
        attrs.sm_info.resize(k + 1, None);
    }
    attrs.sm_info[k] = Some(v);
    attrs.mask.set_index(lamplighter_config::attrs::ATTR_INDEX_FLG_SMINFO | k as u32);
}

/// set_uint_info
pub(crate) fn set_uint_info(smi: &SmInstance, attrs: &mut AttrSet, i: u32, v: u32) {
    set_info(smi, attrs, i, v.to_string().into_bytes());
}

/// set_bool_info
#[cfg_attr(not(any(feature = "lhsm", all(feature = "lustre", feature = "fid"))), allow(dead_code))]
fn set_bool_info(smi: &SmInstance, attrs: &mut AttrSet, i: u32, v: bool) {
    set_info(smi, attrs, i, if v { b"1".to_vec() } else { b"0".to_vec() });
}

/// The entry's status for this status manager, if it is known
// (lhsm's, then backup's: unused in a build without them)
#[cfg_attr(not(any(feature = "lhsm", all(feature = "lustre", feature = "fid"))), allow(dead_code))]
fn status_of<'x>(smi: &SmInstance, attrs: &'x AttrSet) -> Option<&'x [u8]> {
    let k = smi.smi_index as usize;
    if attrs.mask.status & (1 << k) == 0 {
        return None;
    }
    Some(attrs.status.get(k).and_then(|s| s.as_deref()).map(lamplighter_config::cstr).unwrap_or(b""))
}

/// set_status_attr
pub(crate) fn set_status_attr(smi: &SmInstance, attrs: &mut AttrSet, st: &str) -> i32 {
    let k = smi.smi_index as usize;
    if attrs.status.len() <= k {
        attrs.status.resize(k + 1, None);
    }
    attrs.status[k] = Some(st.as_bytes().to_vec());
    attrs.mask.set_index(ATTR_INDEX_FLG_STATUS | smi.smi_index);
    0
}

/// smi->sm->get_status_func: 0, or a negative errno.
/// (`path`: the entry's, by FID in Lustre builds; `fs_path`: the
/// filesystem's root)
#[allow(clippy::too_many_arguments)]
pub fn get_status(log: &LogState, smi: &SmInstance, cfg: &SmConfig, id: &EntryId, path: &[u8], fs_path: &[u8],
                  attrs_in: &AttrSet, changed: &mut AttrSet) -> i32 {
    let _ = (path, fs_path);
    match (smi.sm.name, cfg) {
        #[cfg(all(feature = "lustre", feature = "fid"))]
        ("backup", SmConfig::Backup { .. }) => backup::status(log, smi, cfg, id, path, fs_path, attrs_in, changed),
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
        #[cfg(all(feature = "lustre", feature = "fid"))]
        "backup" => backup::cl_cb(smi, c, refreshed, getit, action),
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
        #[cfg(all(feature = "lustre", feature = "fid"))]
        "backup" => backup::softrm_filter(log, smi, id, attrs),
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

/// The backup status manager (backup.c, built without shook: a POSIX
/// backend directory, in builds with Lustre and FIDs)
#[cfg(all(feature = "lustre", feature = "fid"))]
pub(crate) mod backup {
    use super::*;
    use lamplighter_config::attrs::{ATTR_INDEX_FULLPATH, ATTR_INDEX_LAST_MOD, ATTR_INDEX_NAME, ATTR_INDEX_TYPE};
    use lamplighter_config::cat;
    use lamplighter_config::logs::{LVL_CRIT, LVL_EVENT, LVL_FULL, LVL_VERB};
    use std::ffi::CString;

    const TAG: &str = "Backup";
    // file_status_t, as backup_status_list
    const NEW: &str = "new";
    const MODIFIED: &str = "modified";
    const ARCHIVE_RUNNING: &str = "archiving";
    const SYNCHRO: &str = "synchro";
    // backup_info_e
    const ATTR_BK_PATH: u32 = 0;
    const ATTR_LAST_ARCH: u32 = 1;
    const UNK_PATH: &[u8] = b"__unknown_path";
    const UNK_NAME: &[u8] = b"__unknown_name";
    const COPY_EXT: &[u8] = b"xfer";
    const TRASH_DIR: &[u8] = b".orphans";

    struct Cfg<'c> {
        root: &'c [u8],
        compress: bool,
        copy_timeout: i64,
    }

    fn cfg_of(cfg: &SmConfig) -> Cfg<'_> {
        match cfg {
            SmConfig::Backup { root, compress, copy_timeout, .. } =>
                Cfg { root: lamplighter_config::cstr(root), compress: *compress, copy_timeout: *copy_timeout },
            _ => Cfg { root: b"", compress: false, copy_timeout: 0 },
        }
    }

    fn errno() -> i32 {
        std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
    }

    fn c(p: &[u8]) -> CString {
        CString::new(lamplighter_config::cstr(p)).unwrap_or_default()
    }

    fn lstat(p: &[u8]) -> Result<libc::stat, i32> {
        let cp = c(p);
        // SAFETY: a C string and our buffer
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::lstat(cp.as_ptr(), &mut st) != 0 {
                return Err(errno());
            }
            Ok(st)
        }
    }

    fn readlink(p: &[u8]) -> Result<Vec<u8>, i32> {
        let cp = c(p);
        let mut buf = vec![0u8; 4096];
        // SAFETY: a C string and our buffer
        let n = unsafe { libc::readlink(cp.as_ptr(), buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
        if n < 0 {
            return Err(errno());
        }
        // (C wrote its NUL one past a full buffer)
        buf.truncate((n as usize).min(4095));
        Ok(buf)
    }

    /// backup_init: the backend must be mounted (check_fs_info)
    pub(super) fn init(log: &LogState, cfg: &SmConfig) -> i32 {
        let SmConfig::Backup { root, mnt_type, check_mounted, .. } = cfg else { return 0 };
        match lamplighter_listmgr::fsinfo::check_mount(log, lamplighter_config::cstr(root),
                                                      lamplighter_config::cstr(mnt_type), *check_mounted) {
            Ok(_) => 0,
            Err(rc) => rc,
        }
    }

    /// is_shell_special, is_allowed_char: clean_bad_chars
    fn clean_bad_chars(p: &mut [u8]) {
        const SPECIALS: &[u8] = b"`#$*?!|;&<>[]{}'\"\\";
        for ch in p.iter_mut() {
            let ok = ch.is_ascii() && (0x20..0x7f).contains(ch) && !ch.is_ascii_whitespace() && *ch != 0x0b
                && !SPECIALS.contains(ch);
            if !ok {
                *ch = b'_';
            }
        }
    }

    /// relative_path: `fullpath` below `root`
    fn relative_path(log: &LogState, fullpath: &[u8], root: &[u8]) -> Option<Vec<u8>> {
        if fullpath == root {
            return Some(Vec::new());
        }
        let mut r = root.to_vec();
        if r.len() > 1 && r.last() != Some(&b'/') {
            r.push(b'/');
        }
        if !fullpath.starts_with(&r) {
            logs::display(log, LVL_MAJOR, "RelPath", &cat!(b"ERROR: file path '", fullpath,
                b"' is not under filesystem root '", r, b"'"));
            return None;
        }
        Some(fullpath[r.len()..].to_vec())
    }

    /// The path of `rel` in the backend
    fn under_root(root: &[u8], rel: &[u8]) -> Vec<u8> {
        if root == b"/" { cat!(b"/", rel) } else { cat!(root, b"/", rel) }
    }

    /// The backend path when the entry's path is not known (or not under
    /// the root): <root>/__unknown_path/<name>
    fn unknown_path(root: &[u8], attrs: &AttrSet) -> Vec<u8> {
        let fname: Vec<u8> = if attrs.has(ATTR_INDEX_FULLPATH) {
            let f = lamplighter_config::cstr(&attrs.fullpath);
            f.strip_prefix(b"/").unwrap_or(f).to_vec()
        } else if attrs.has(ATTR_INDEX_NAME) {
            lamplighter_config::cstr(&attrs.name).to_vec()
        } else {
            UNK_NAME.to_vec()
        };
        if root == b"/" { cat!(b"/", UNK_PATH, b"/", fname) } else { cat!(root, b"/", UNK_PATH, b"/", fname) }
    }

    fn bk_path_of<'x>(smi: &SmInstance, attrs: &'x AttrSet) -> Option<&'x [u8]> {
        let k = smi.sm_info_offset + ATTR_BK_PATH;
        attrs.sm_info_of(k).map(lamplighter_config::cstr)
    }

    /// entry2backend_path(FOR_LOOKUP), or FOR_NEW_COPY (`new_copy`: a
    /// path built from scratch, whatever the previous one)
    fn backend_path_for(log: &LogState, smi: &SmInstance, cfg: &Cfg, id: &EntryId, fs_path: &[u8], attrs: &AttrSet,
                        new_copy: bool) -> Vec<u8> {
        let full = attrs.has(ATTR_INDEX_FULLPATH).then(|| lamplighter_config::cstr(&attrs.fullpath));
        let rel = || full.filter(|f| f.first() == Some(&b'/')).and_then(|f| relative_path(log, f, fs_path));
        let prev = bk_path_of(smi, attrs);
        if let Some(prev) = prev {
            logs::display(log, LVL_DEBUG, TAG, &cat!(if new_copy { b"NEW_COPY".as_slice() } else { b"LOOKUP" },
                b": previous backend_path: ", prev));
            if !new_copy {
                // for lookup, the previous path in the backend
                return prev.to_vec();
            }
        }
        // (with a previous path, a directory gets a new copy's name too)
        let is_dir = prev.is_none() && attrs.has(ATTR_INDEX_TYPE) && attrs.type_.eq_ignore_ascii_case(b"dir");
        let mut p = match rel() {
            Some(r) => {
                if is_dir {
                    logs::display(log, LVL_DEBUG, TAG, &cat!(full.unwrap_or_default(),
                        b" is a directory: backend path is the same"));
                }
                under_root(cfg.root, &r)
            }
            None => unknown_path(cfg.root, attrs),
        };
        clean_bad_chars(&mut p);
        if is_dir {
            return p;
        }
        // __<fid> after the name
        let fid = id.to_str();
        p.extend_from_slice(b"__");
        p.extend_from_slice(fid.trim_start_matches('[').trim_end_matches(']').as_bytes());
        // compressed files end with 'z'
        if cfg.compress && attrs.type_.eq_ignore_ascii_case(b"file") {
            p.push(b'z');
        }
        p
    }

    /// entry_is_archiving: the copy's last action time, 0 when no copy
    /// runs, or a negative errno
    fn entry_is_archiving(bkpath: &[u8]) -> i64 {
        match lstat(&cat!(bkpath, b".", COPY_EXT)) {
            Err(e) if e == libc::ENOENT || e == libc::ESTALE => 0,
            Err(e) => -(e as i64),
            // (C returned it as an int)
            Ok(st) => st.st_mtime.max(st.st_ctime).max(st.st_atime) as i32 as i64,
        }
    }

    /// check_running_copy: 1 if a copy runs, 0 if none (a timed-out one
    /// is cleaned), or a negative errno
    fn check_running_copy(log: &LogState, cfg: &Cfg, bkpath: &[u8]) -> i64 {
        let rc = entry_is_archiving(bkpath);
        if rc < 0 {
            logs::display(log, LVL_MAJOR, TAG, &cat!(format!("Error {rc} checking if copy is running for ")
                .as_bytes(), bkpath, b": ", crate::strerror(-rc as i32).as_bytes()));
            return rc;
        } else if rc > 0 {
            let idle = crate::now() - rc;
            if cfg.copy_timeout != 0 && idle > cfg.copy_timeout {
                logs::display(log, LVL_EVENT, TAG, &cat!(b"Copy timed out for ", bkpath,
                    format!(" (inactive for {}s)", idle as u32).as_bytes()));
                // transfer_cleanup
                let x = c(&cat!(bkpath, b".", COPY_EXT));
                // SAFETY: a C string
                unsafe { libc::unlink(x.as_ptr()) };
            } else {
                logs::display(log, LVL_DEBUG, TAG, &cat!(b"'", bkpath,
                    format!("' is being archived (last mod: {}s ago)", idle as u32).as_bytes()));
                return 1;
            }
        }
        0
    }

    /// bk_lstat: the backend entry (a file: compressed or not); its
    /// metadata and whether it is compressed, or an errno
    fn bk_lstat(bkpath: &[u8], check_compressed: bool) -> (Result<libc::stat, i32>, bool) {
        let mut compressed = bkpath.last() == Some(&b'z');
        if !check_compressed {
            return (lstat(bkpath), compressed);
        }
        let first = lstat(bkpath);
        let e = match first {
            Ok(st) => return (Ok(st), compressed),
            Err(e) => e,
        };
        if e == libc::ENOENT || e == libc::ESTALE {
            let other = if compressed { bkpath[..bkpath.len() - 1].to_vec() } else { cat!(bkpath, b"z") };
            match lstat(&other) {
                Ok(st) => {
                    compressed = !compressed;
                    return (Ok(st), compressed);
                }
                Err(e2) => return (Err(e2), compressed),
            }
        }
        (Err(e), compressed)
    }

    /// move_orphan: to <root>/.orphans
    fn move_orphan(log: &LogState, cfg: &Cfg, path: &[u8]) -> i32 {
        let dir = cat!(cfg.root, b"/", TRASH_DIR);
        if dir.len() >= 4096 {
            return -libc::EOVERFLOW;
        }
        let cd = c(&dir);
        // SAFETY: a C string
        if unsafe { libc::mkdir(cd.as_ptr(), 0o750) } != 0 && errno() != libc::EEXIST {
            let e = errno();
            logs::display(log, LVL_MAJOR, TAG, &cat!(b"Error creating directory ", dir, b": ",
                crate::strerror(e).as_bytes()));
            return -e;
        }
        // basename(3)
        let trimmed = {
            let mut t = path;
            while t.len() > 1 && t.last() == Some(&b'/') {
                t = &t[..t.len() - 1];
            }
            t
        };
        let fname = match trimmed.iter().rposition(|&b| b == b'/') {
            Some(i) if trimmed.len() > 1 => &trimmed[i + 1..],
            _ => trimmed,
        };
        if fname.is_empty() || fname == b"/" {
            logs::display(log, LVL_MAJOR, TAG, &cat!(b"Invalid path '", path, b"'"));
            return -libc::EINVAL;
        }
        let dest = cat!(cfg.root, b"/", TRASH_DIR, b"/", fname);
        if dest.len() >= 4096 {
            return -libc::EOVERFLOW;
        }
        let (cs, cdst) = (c(path), c(&dest));
        // SAFETY: C strings
        if unsafe { libc::rename(cs.as_ptr(), cdst.as_ptr()) } != 0 {
            let e = errno();
            logs::display(log, LVL_MAJOR, TAG, &cat!(b"Error moving '", path, b"' to '", dest, b"'"));
            return -e;
        }
        logs::display(log, LVL_EVENT, TAG, &cat!(b"'", path, b"' moved to '", dest, b"'"));
        0
    }

    fn set_bkpath(smi: &SmInstance, a: &mut AttrSet, p: &[u8]) {
        set_info(smi, a, ATTR_BK_PATH, p.to_vec());
    }

    // --- the archive (stage 6e): backup.c's copy_executor --------------------

    /// backup_config.compress
    pub(crate) fn compress(cfg: &SmConfig) -> bool {
        cfg_of(cfg).compress
    }

    /// remove_executor's path: the copy's path in the backend, from the
    /// database, or else guessed (and logged)
    pub(crate) fn remove_path(log: &LogState, smi: &SmInstance, cfg: &SmConfig, id: &EntryId, fs_path: &[u8],
                              a: &AttrSet) -> Vec<u8> {
        if let Some(p) = bk_path_of(smi, a) {
            return p.to_vec();
        }
        let lvl = if a.has(ATTR_INDEX_TYPE) && lamplighter_config::cstr(&a.type_).eq_ignore_ascii_case(b"file") {
            LVL_EVENT
        } else {
            LVL_VERB
        };
        let p = backend_path_for(log, smi, &cfg_of(cfg), id, fs_path, a, false);
        logs::display(log, lvl, TAG, &cat!(format!("No backend path is set for {}, guess it could be '", id.to_str())
            .as_bytes(), p.as_slice(), b"'"));
        p
    }

    /// set_backup_status(STATUS_UNKNOWN): no status (C's set_status_attr
    /// with NULL clears it)
    fn clear_status(smi: &SmInstance, a: &mut AttrSet) {
        a.mask.status &= !(1 << smi.smi_index);
    }

    /// copy_action_precheck: the backend path for the new copy, the
    /// entry's type (file or link), and whether a previous copy is to be
    /// removed once this one is done; or a negative errno
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn archive_precheck(log: &LogState, smi: &SmInstance, cfg: &SmConfig, id: &EntryId, fspath: &[u8],
                                   fs_path: &[u8], a: &mut AttrSet) -> Result<(Vec<u8>, bool, bool), i32> {
        let c = cfg_of(cfg);
        if a.mask.status & (1 << smi.smi_index) == 0 {
            logs::display(log, LVL_DEBUG, TAG, &cat!(smi.db_field.as_slice(),
                b" not provided to perform pre-copy checks"));
            let snapshot = a.clone();
            let rc = status(log, smi, cfg, id, fspath, fs_path, &snapshot, a);
            if rc != 0 {
                return Err(rc);
            }
        }
        if !a.has(ATTR_INDEX_TYPE) {
            logs::display(log, LVL_MAJOR, TAG, b"Missing mandatory attribute 'type' to perform pre-copy checks");
            return Err(-libc::EINVAL);
        }
        let t = lamplighter_config::cstr(&a.type_).to_vec();
        let is_link = t.eq_ignore_ascii_case(b"symlink");
        if !t.eq_ignore_ascii_case(b"file") && !is_link {
            logs::display(log, LVL_MAJOR, TAG, &cat!(b"Unsupported type for copy operation: ", t));
            return Err(-libc::ENOTSUP);
        }
        let bkpath = backend_path_for(log, smi, &c, id, fs_path, a, true);
        let st = status_of(smi, a).unwrap_or(b"").to_vec();
        let mut moved = false;
        if st == NEW.as_bytes() {
            // (C returned -errno, 0 when the copy exists: the run went on
            // and overwrote it, a success. An error: EEXIST.)
            match lstat(&bkpath) {
                Err(e) if e == libc::ENOENT => {}
                r => {
                    let e = r.err().unwrap_or(libc::EEXIST);
                    logs::display(log, LVL_MAJOR, TAG, &cat!(b"ERROR: new entry ", bkpath.as_slice(),
                        format!(" already exists in the backend?! errno={e}, {}", crate::strerror(e)).as_bytes()));
                    return Err(-e);
                }
            }
        } else if st == MODIFIED.as_bytes() || st == ARCHIVE_RUNNING.as_bytes() {
            let rc = check_running_copy(log, &c, &bkpath);
            if rc < 0 {
                return Err(rc as i32);
            } else if rc > 0 {
                return Err(-libc::EALREADY);
            }
            if let Some(bp) = bk_path_of(smi, a) {
                moved = true;
                if let Err(e) = lstat(bp) {
                    logs::display(log, LVL_MAJOR, TAG, &cat!(b"Warning: previous copy ", bp,
                        format!(" not found in the backend (errno={e}, {}): entry will be archived again as ",
                            crate::strerror(e)).as_bytes(), bkpath.as_slice(), b"."));
                }
            }
        } else {
            logs::display(log, LVL_MAJOR, TAG, &cat!(b"Unexpected status '", st, b"' in copy_action_precheck()"));
            return Err(-libc::EINVAL);
        }
        Ok((bkpath, is_link, moved))
    }

    /// get_orig_dir_md: the metadata of the directory that a directory
    /// copies (TO_BACKEND: the filesystem's, for a backend directory;
    /// `to_fs`: the backend's, for a directory of the filesystem)
    fn orig_dir_md(log: &LogState, root: &[u8], fs_path: &[u8], dir: &[u8], to_fs: bool) -> Option<libc::stat> {
        let (dest, src) = if to_fs { (fs_path, root) } else { (root, fs_path) };
        let rel = relative_path(log, dir, dest)?;
        let orig = cat!(src, b"/", rel);
        logs::display(log, LVL_FULL, TAG, &cat!(b"Target directory: ", dir, b", source directory: ", orig.as_slice()));
        match lstat(&orig) {
            Ok(st) => Some(st),
            Err(e) => {
                logs::display(log, LVL_DEBUG, TAG, &cat!(b"Cannot stat ", orig.as_slice(),
                    format!(": {}", crate::strerror(e)).as_bytes()));
                None
            }
        }
    }

    /// mkdir(2) of a directory, with the mode and owner of the one it
    /// copies when there is one
    fn mkdir_clone(log: &LogState, root: &[u8], fs_path: &[u8], dir: &[u8], default_mode: u32, to_fs: bool) -> i32 {
        let orig = orig_dir_md(log, root, fs_path, dir, to_fs);
        let mode = orig.map_or(default_mode, |st| st.st_mode & 0o7777);
        logs::display(log, LVL_FULL, TAG, &cat!(b"mkdir(", dir, b")"));
        let cp = c(dir);
        // SAFETY: mkdir(2) and lchown(2) on a C string
        if unsafe { libc::mkdir(cp.as_ptr(), mode as libc::mode_t) } != 0 && errno() != libc::EEXIST {
            let e = errno();
            logs::display(log, LVL_CRIT, TAG, &cat!(b"mkdir(", dir, format!(") failed: {}", crate::strerror(e)).as_bytes()));
            return -e;
        }
        if let Some(st) = orig {
            if unsafe { libc::lchown(cp.as_ptr(), st.st_uid, st.st_gid) } != 0 {
                logs::display(log, LVL_MAJOR, TAG, &cat!(b"Error setting owner/group for '", dir,
                    format!("': {}", crate::strerror(errno())).as_bytes()));
            }
        }
        0
    }

    /// dirname(3) of a path
    fn dirname(child: &[u8]) -> Vec<u8> {
        match child.iter().rposition(|&x| x == b'/') {
            None => b".".to_vec(),
            Some(0) => b"/".to_vec(),
            Some(i) => child[..i].to_vec(),
        }
    }

    /// mkdir_recurse_clone_attrs: `dir` and the directories above it,
    /// below the backend's root (TO_BACKEND) or the filesystem's
    /// (`to_fs`), with the modes and owners of those they copy
    fn mkdir_recurse_clone(log: &LogState, root: &[u8], fs_path: &[u8], dir: &[u8], to_fs: bool) -> i32 {
        let base = if to_fs { fs_path } else { root };
        let mut pos = 0;
        if !(to_fs && !dir.is_empty() && dir[0] != b'/') {
            if !dir.starts_with(base) {
                logs::display(log, LVL_MAJOR, TAG, &cat!(b"Error: '", dir, b"' is not under ",
                    if to_fs { b"filesystem".as_slice() } else { b"backend" }, b" root '", base, b"'"));
                return -libc::EINVAL;
            }
            let rest = &dir[base.len()..];
            if rest.is_empty() {
                return 0;
            }
            if rest[0] != b'/' {
                logs::display(log, LVL_MAJOR, TAG, &cat!(b"Error: '", dir, b"' is not under backend root '", base,
                    b"'"));
                return -libc::EINVAL;
            }
            pos = base.len() + 1;
        }
        while let Some(o) = dir[pos..].iter().position(|&x| x == b'/') {
            let part = &dir[..pos + o];
            match lstat(part) {
                Ok(st) if st.st_mode & libc::S_IFMT != libc::S_IFDIR => {
                    logs::display(log, LVL_CRIT, TAG, &cat!(b"Cannot create directory '", part,
                        b"': existing non-directory"));
                    return -libc::ENOTDIR;
                }
                Ok(_) => {}
                Err(e) if e != libc::ENOENT => {
                    logs::display(log, LVL_CRIT, TAG, &cat!(b"Cannot lstat() '", part,
                        format!("': {}", crate::strerror(e)).as_bytes()));
                    return -e;
                }
                Err(_) => {
                    let rc = mkdir_clone(log, root, fs_path, part, 0o750, to_fs);
                    if rc != 0 {
                        return rc;
                    }
                }
            }
            pos += o + 1;
        }
        mkdir_clone(log, root, fs_path, dir, 0o750, to_fs)
    }

    /// create_parent_in_backend (mkdir_recurse_clone_attrs, TO_BACKEND):
    /// the backend directories above `child`, with the modes and owners of
    /// the filesystem's
    pub(crate) fn create_parent_in_backend(log: &LogState, cfg: &SmConfig, fs_path: &[u8], child: &[u8]) -> i32 {
        mkdir_recurse_clone(log, cfg_of(cfg).root, fs_path, &dirname(child), false)
    }

    /// backup_symlink: a symbolic link's copy in the backend
    pub(crate) fn archive_symlink(log: &LogState, smi: &SmInstance, a: &mut AttrSet, src: &[u8], dst: &[u8]) -> i32 {
        let link = match readlink(src) {
            Ok(l) => l,
            Err(e) => {
                logs::display(log, LVL_MAJOR, TAG, &cat!(b"Error reading symlink contents (", src,
                    format!("): {}", crate::strerror(e)).as_bytes()));
                return -e;
            }
        };
        let (cl, cd) = (c(&link), c(dst));
        // SAFETY: symlink(2) on C strings
        if unsafe { libc::symlink(cl.as_ptr(), cd.as_ptr()) } != 0 {
            let e = errno();
            logs::display(log, LVL_MAJOR, TAG, &cat!(b"Error creating symlink ", dst, b"->\"", link.as_slice(),
                format!("\" in backend: {}", crate::strerror(e)).as_bytes()));
            return -e;
        }
        set_status_attr(smi, a, SYNCHRO);
        set_bkpath(smi, a, dst);
        set_uint_info(smi, a, ATTR_LAST_ARCH, crate::now() as u32);
        match lstat(src) {
            Err(e) => {
                logs::display(log, LVL_EVENT, TAG, &cat!(b"Error performing lstat(", src,
                    format!("): {}", crate::strerror(e)).as_bytes()));
                clear_status(smi, a);
            }
            // SAFETY: lchown(2) on a C string
            Ok(st) => if unsafe { libc::lchown(cd.as_ptr(), st.st_uid, st.st_gid) } != 0 {
                logs::display(log, LVL_EVENT, TAG, &cat!(b"error setting owner/group in backend on ", dst,
                    format!(": {}", crate::strerror(errno())).as_bytes()));
            },
        }
        0
    }

    /// wrap_file_copy, after its copy action: the temporary copy given the
    /// file's mtime and renamed, the previous copy removed if it moved, the
    /// status set and the file's attributes checked again
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn archive_file_done(log: &LogState, smi: &SmInstance, a: &mut AttrSet, srcpath: &[u8],
                                    bkpath: &[u8], moved: bool, rc: i32, numbers: bool, only_atime: bool) -> i32 {
        let tmp = cat!(bkpath, b".", COPY_EXT);
        let ctmp = c(&tmp);
        if rc != 0 {
            // SAFETY: unlink(2) on a C string
            unsafe { libc::unlink(ctmp.as_ptr()) };
            set_status_attr(smi, a, MODIFIED);
            return rc;
        }
        if a.has(lamplighter_config::attrs::ATTR_INDEX_LAST_MOD) {
            let tb = libc::utimbuf { actime: crate::now() as libc::time_t, modtime: a.last_mod as libc::time_t };
            // SAFETY: utime(2) on a C string
            if unsafe { libc::utime(ctmp.as_ptr(), &tb) } != 0 {
                logs::display(log, LVL_CRIT, TAG, &cat!(b"Error setting mtime for file ", tmp.as_slice(),
                    format!(": {}", crate::strerror(errno())).as_bytes()));
            }
        }
        let cbk = c(bkpath);
        // SAFETY: rename(2) on C strings
        if unsafe { libc::rename(ctmp.as_ptr(), cbk.as_ptr()) } != 0 {
            let e = errno();
            logs::display(log, LVL_CRIT, TAG, &cat!(b"Error renaming tmp copy file '", tmp.as_slice(),
                b"' to final name '", bkpath, format!("': {}", crate::strerror(e)).as_bytes()));
            set_status_attr(smi, a, MODIFIED);
            return -e;
        }
        if moved {
            if let Some(bp) = bk_path_of(smi, a).map(|b| b.to_vec()) {
                if bp != bkpath {
                    logs::display(log, LVL_DEBUG, TAG, &cat!(b"Removing previous copy ", bp.as_slice()));
                    let cbp = c(&bp);
                    // SAFETY: unlink(2) on a C string
                    if unsafe { libc::unlink(cbp.as_ptr()) } != 0 {
                        logs::display(log, LVL_DEBUG, TAG, &cat!(b"Error removing previous copy ", bp.as_slice(),
                            format!(": {}", crate::strerror(errno())).as_bytes()));
                    }
                }
            }
        }
        set_status_attr(smi, a, SYNCHRO);
        set_bkpath(smi, a, bkpath);
        set_uint_info(smi, a, ATTR_LAST_ARCH, crate::now() as u32);
        let info = match lstat(srcpath) {
            Ok(st) => st,
            Err(e) => {
                logs::display(log, LVL_EVENT, TAG, &cat!(b"Error performing final lstat(", srcpath,
                    format!("): {}", crate::strerror(e)).as_bytes()));
                clear_status(smi, a);
                return -e;
            }
        };
        if info.st_mtime as i64 != a.last_mod as i64 || info.st_size as u64 != a.size {
            logs::display(log, LVL_EVENT, TAG, &cat!(b"Entry ", srcpath, format!(" has been modified during \
                transfer: size before/after: {}/{}, mtime before/after: {}/{}", a.size, info.st_size,
                a.last_mod as u32, info.st_mtime).as_bytes()));
            set_status_attr(smi, a, MODIFIED);
        }
        lamplighter_listmgr::attrset::stat2attrs(&info, a, numbers, only_atime);
        0
    }

    /// backup_status
    #[allow(clippy::too_many_arguments)]
    pub(super) fn status(log: &LogState, smi: &SmInstance, cfg: &SmConfig, id: &EntryId, fspath: &[u8],
                         fs_path: &[u8], attrs: &AttrSet, changed: &mut AttrSet) -> i32 {
        let cfg = cfg_of(cfg);
        if !attrs.has(ATTR_INDEX_LAST_MOD) || !attrs.has(ATTR_INDEX_TYPE) {
            logs::display(log, LVL_MAJOR, TAG, b"Missing mandatory attribute for checking entry status");
            return -libc::EINVAL;
        }
        let bkpath = backend_path_for(log, smi, &cfg, id, fs_path, attrs, false);
        let t = lamplighter_config::cstr(&attrs.type_);
        let (is_file, is_link) = (t == b"file", t == b"symlink");
        if !is_file && !is_link {
            logs::display(log, LVL_VERB, TAG, &cat!(b"Unsupported type ", t, b" for this backend"));
            return -libc::ENOTSUP;
        }
        if is_file {
            let rc = check_running_copy(log, &cfg, &bkpath);
            if rc < 0 {
                return rc as i32;
            } else if rc > 0 {
                return set_status_attr(smi, changed, ARCHIVE_RUNNING);
            }
        }
        let (r, compressed) = bk_lstat(&bkpath, is_file);
        let bkmd = match r {
            Ok(st) => st,
            Err(e) if e != libc::ENOENT && e != libc::ESTALE => {
                logs::display(log, LVL_MAJOR, TAG, &cat!(b"Lookup error for path '", bkpath, b"': ",
                    crate::strerror(e).as_bytes()));
                return -e;
            }
            Err(e) => {
                logs::display(log, LVL_DEBUG, TAG, &cat!(b"'", bkpath, b"' does not exist in the backend (new \
                    entry): ", crate::strerror(e).as_bytes()));
                return set_status_attr(smi, changed, NEW);
            }
        };
        let fmt = bkmd.st_mode & libc::S_IFMT;
        let orphan = |changed: &mut AttrSet| {
            logs::display(log, LVL_MAJOR, TAG, &cat!(b"Different type in backend for entry ", bkpath,
                b". Moving it to orphan dir."));
            let rc = move_orphan(log, &cfg, &bkpath);
            if rc != 0 {
                return rc;
            }
            set_status_attr(smi, changed, NEW)
        };
        let st = if is_file {
            if fmt != libc::S_IFREG {
                return orphan(changed);
            }
            if attrs.last_mod != bkmd.st_mtime as u64 || (attrs.size != bkmd.st_size as u64 && !compressed) {
                if (attrs.last_mod as i64) < bkmd.st_mtime {
                    logs::display(log, LVL_MAJOR, TAG, &cat!(b"Warning: mtime in filesystem < mtime in backend (",
                        bkpath, b")"));
                }
                MODIFIED
            } else {
                SYNCHRO
            }
        } else {
            if fmt != libc::S_IFLNK {
                return orphan(changed);
            }
            let lnk1 = match readlink(&bkpath) {
                Ok(l) => l,
                // the entry disappeared
                Err(e) if e == libc::ENOENT => return set_status_attr(smi, changed, NEW),
                Err(e) => return -e,
            };
            logs::display(log, LVL_FULL, TAG, &cat!(b"backend symlink => ", lnk1));
            let lnk2 = match readlink(fspath) {
                Ok(l) => l,
                Err(e) => {
                    logs::display(log, LVL_EVENT, TAG, &cat!(b"Error performing readlink(", fspath, b"): ",
                        crate::strerror(e).as_bytes()));
                    return -e;
                }
            };
            logs::display(log, LVL_FULL, TAG, &cat!(b"FS symlink => ", lnk2));
            if lnk1 != lnk2 { MODIFIED } else { SYNCHRO }
        };
        set_status_attr(smi, changed, st);
        set_bkpath(smi, changed, &bkpath);
        0
    }

    /// backup_softrm_filter
    pub(super) fn softrm_filter(log: &LogState, smi: &SmInstance, id: &EntryId, attrs: &AttrSet) -> ProcAction {
        if status_of(smi, attrs) == Some(NEW.as_bytes()) {
            logs::display(log, LVL_DEBUG, TAG, format!("Removing 'new' entry ({}): no remove in backend",
                id.to_str()).as_bytes());
            return ProcAction::RmAll;
        }
        // in doubt, SOFT_RM: at worst, a useless backup_rm
        ProcAction::SoftrmAlways
    }

    /// backup_cl_cb (backup_ignore ignores nothing without shook)
    #[cfg(feature = "changelogs")]
    pub(super) fn cl_cb(smi: &SmInstance, c: &ClCtx, refreshed: &mut AttrSet, getit: &mut bool,
                        action: &mut ProcAction) -> i32 {
        use crate::chglog::*;
        let rec = c.rec;
        match rec.type_ {
            CL_CREATE | CL_SOFTLINK => {
                if status_of(smi, c.attrs).is_none() {
                    set_status_attr(smi, refreshed, NEW);
                    *getit = false;
                }
            }
            CL_MKDIR | CL_RMDIR => *getit = false,
            CL_MTIME | CL_TRUNC | CL_CLOSE => {
                let st = status_of(smi, c.attrs);
                if st.map_or(true, |s| s != NEW.as_bytes() && s != MODIFIED.as_bytes()) {
                    logs::display(c.log, LVL_DEBUG, TAG, &cat!(b"Getstatus needed because this is a ",
                        type2str(rec.type_).as_bytes(), b" event and status is not already 'modified' or 'new': \
                        status=", st.unwrap_or(b"<not set>")));
                    *getit = true;
                }
            }
            CL_UNLINK if rec.flags & CLF_UNLINK_LAST != 0 => *action = softrm_filter(c.log, smi, c.id, c.attrs),
            _ => {}
        }
        0
    }

    // --- undelete and rebind (stage 7): backup.c's backup_recover ---------------

    use crate::undelete::{RecovStatus, UndelEnv};
    use lamplighter_config::attrs::{ATTR_INDEX_GID, ATTR_INDEX_LINK, ATTR_INDEX_MODE, ATTR_INDEX_PARENT_ID,
                                    ATTR_INDEX_SIZE, ATTR_INDEX_UID};
    use lamplighter_config::logs::LVL_DEBUG as DBG;

    fn is_zip_name(p: &[u8]) -> bool {
        p.last() == Some(&b'z')
    }

    fn nobrace(id: &EntryId) -> String {
        id.to_str().trim_start_matches('[').trim_end_matches(']').to_string()
    }

    /// The backup instance's configuration, with `compress` as given
    fn cfg_z(cfg: &SmConfig, compress: bool) -> Cfg<'_> {
        Cfg { compress, ..cfg_of(cfg) }
    }

    /// backup_rebind: a recovered file's copy moved in the backend to the
    /// name of its new FID; its new backend path (the old one when it could
    /// not move), or an error
    fn rebind(env: &UndelEnv, smi: &SmInstance, cfg: &SmConfig, fs_path: &[u8], old_bk: &[u8], new_id: &EntryId)
              -> Result<Vec<u8>, i32> {
        let log = env.log;
        let compressed = is_zip_name(old_bk);
        let fidpath = env.fs.fid_path(new_id);
        let st = match lstat(&fidpath) {
            Ok(st) => st,
            Err(e) => {
                logs::display(log, LVL_CRIT, TAG, format!("ERROR: lstat() failed on target {}: {}", new_id.to_str(),
                    crate::strerror(e)).as_bytes());
                return Err(-e);
            }
        };
        if st.st_mode & libc::S_IFMT != libc::S_IFREG {
            logs::display(log, LVL_MAJOR, TAG, b"backup_rebind() is only supported for files");
            return Err(-libc::ENOTSUP);
        }
        let mut a = AttrSet::default();
        lamplighter_listmgr::attrset::stat2attrs(&st, &mut a, env.numbers, env.only_atime);
        a.fullpath = fs_path.to_vec();
        a.mask.set_index(ATTR_INDEX_FULLPATH);
        let mut new_bk = backend_path_for(log, smi, &cfg_z(cfg, compressed), new_id, env.fs_path, &a, true);
        if compressed && !is_zip_name(&new_bk) {
            new_bk.push(b'z');
        }
        let rc = create_parent_in_backend(log, cfg, env.fs_path, &new_bk);
        if rc != 0 {
            return Err(rc);
        }
        let mut retry = false;
        loop {
            logs::display(log, DBG, TAG, &cat!(b"Moving entry in the backend: '", old_bk, b"'->'", new_bk.as_slice(),
                b"'"));
            let (co, cn) = (c(old_bk), c(&new_bk));
            // SAFETY: rename(2) on C strings
            if unsafe { libc::rename(co.as_ptr(), cn.as_ptr()) } == 0 {
                return Ok(new_bk);
            }
            let e = errno();
            if !retry && e == libc::EXDEV {
                logs::display(log, LVL_MAJOR, TAG, &cat!(b"Could not move entry in the backend because target path is \
                    in different device (error EXDEV): '", old_bk, b"'->'", new_bk.as_slice(), b"'"));
                // the same directory in the backend, a new name
                let fname = fs_path.rsplit(|&x| x == b'/').next().unwrap_or(fs_path);
                new_bk = cat!(dirname(old_bk), b"/", fname, b"__", nobrace(new_id).as_bytes());
                retry = true;
                logs::display(log, LVL_MAJOR, TAG, &cat!(b"Trying to rename to '", new_bk.as_slice(), b"' instead"));
                continue;
            }
            logs::display(log, LVL_MAJOR, TAG, &cat!(b"Could not move entry in the backend ('", old_bk, b"'->'",
                new_bk.as_slice(), format!("'): {}", crate::strerror(e)).as_bytes()));
            return Err(-e);
        }
    }

    /// recov_dir
    fn recov_dir(log: &LogState, fspath: &[u8], a: &AttrSet, set_mode: &mut bool) -> RecovStatus {
        let mode = if a.has(ATTR_INDEX_MODE) { a.mode } else { 0o750 };
        let cp = c(fspath);
        // SAFETY: mkdir(2) on a C string
        if unsafe { libc::mkdir(cp.as_ptr(), mode as libc::mode_t) } != 0 {
            let e = errno();
            if e != libc::EEXIST {
                logs::display(log, LVL_CRIT, TAG, &cat!(b"ERROR: cannot create directory '", fspath,
                    format!("': {}", crate::strerror(e)).as_bytes()));
                return RecovStatus::Error;
            }
            *set_mode = true;
        }
        RecovStatus::NonFile
    }

    /// recov_symlink: its content from the database, or else from the
    /// backend's copy
    fn recov_symlink(log: &LogState, bkpath: &[u8], fspath: &[u8], a: &AttrSet) -> (RecovStatus, Vec<u8>) {
        let link = if a.has(ATTR_INDEX_LINK) {
            lamplighter_config::cstr(&a.link).to_vec()
        } else {
            match readlink(bkpath) {
                Ok(l) => l,
                Err(e) => {
                    logs::display(log, LVL_MAJOR, TAG, &cat!(b"Error reading symlink contents (", bkpath,
                        format!("): {}", crate::strerror(e)).as_bytes()));
                    return (if e == libc::ENOENT { RecovStatus::NoBackup } else { RecovStatus::Error }, Vec::new());
                }
            }
        };
        let (cl, cf) = (c(&link), c(fspath));
        // SAFETY: symlink(2) on C strings
        if unsafe { libc::symlink(cl.as_ptr(), cf.as_ptr()) } != 0 {
            logs::display(log, LVL_MAJOR, TAG, &cat!(b"Error creating symlink ", fspath, b"->\"", link.as_slice(),
                format!("\" in filesystem: {}", crate::strerror(errno())).as_bytes()));
            return (RecovStatus::Error, link);
        }
        (RecovStatus::NonFile, link)
    }

    /// What recov_file learnt of the backend's copy
    struct BkState {
        st: Option<libc::stat>,
        compressed: bool,
        no_copy: bool,
    }

    /// recov_file: the file created, then its data copied back from the
    /// backend by the recovery action (an empty file with no copy is only
    /// created); its mode is the database's, else the copy's
    #[allow(clippy::too_many_arguments)]
    fn recov_file(env: &UndelEnv, smi: &SmInstance, cfg: &SmConfig, old_id: &EntryId, bkpath: &[u8], fspath: &[u8],
                  a: &mut AttrSet, set_mode: &mut bool, bk: &mut BkState) -> RecovStatus {
        let log = env.log;
        let _ = smi;
        if bk.st.is_none() {
            let (r, z) = bk_lstat(bkpath, true);
            bk.compressed = z;
            match r {
                Ok(st) => bk.st = Some(st),
                Err(e) if e != libc::ENOENT => {
                    logs::display(log, LVL_MAJOR, TAG, &cat!(b"Cannot stat '", bkpath,
                        format!("' in backend: {}", crate::strerror(e)).as_bytes()));
                    return RecovStatus::Error;
                }
                Err(_) => {}
            }
        }
        if bk.st.is_none() {
            if !a.has(ATTR_INDEX_SIZE) || a.size != 0 {
                logs::display(log, LVL_MAJOR, TAG, &cat!(fspath, b" has no backup copy (", bkpath, b" not found)"));
                return RecovStatus::NoBackup;
            }
            bk.no_copy = true;
        }
        if let Some(st) = &bk.st {
            if st.st_mode & libc::S_IFMT != libc::S_IFREG {
                logs::display(log, LVL_CRIT, TAG, &cat!(b"ERROR: recovering file from non-file object ", bkpath));
                return RecovStatus::Error;
            }
            // the copy's attributes, where the database has none
            let mut from_bk = AttrSet::default();
            lamplighter_listmgr::attrset::stat2attrs(st, &mut from_bk, env.numbers, env.only_atime);
            lamplighter_listmgr::attrset::merge(env.schema, a, &from_bk, false);
        }
        match lstat(fspath) {
            Ok(_) => {
                logs::display(log, LVL_MAJOR, TAG, &cat!(b"Error: cannot recover '", fspath, b"': already exists"));
                return RecovStatus::Error;
            }
            Err(e) if e != libc::ENOENT => {
                logs::display(log, LVL_MAJOR, TAG, &cat!(b"Unexpected error performing lstat(", fspath,
                    format!("): {}", crate::strerror(e)).as_bytes()));
                return RecovStatus::Error;
            }
            Err(_) => {}
        }
        let SmConfig::Backup { root, check_mounted, recovery_action, .. } = cfg else { return RecovStatus::Error };
        if let (Some(st), true) = (&bk.st, *check_mounted) {
            let backend_dev = lstat(lamplighter_config::cstr(root)).map(|s| s.st_dev).unwrap_or(0);
            if backend_dev != st.st_dev {
                logs::display(log, LVL_MAJOR, TAG, &cat!(b"Source file ", bkpath, b" is not in the same device as target ",
                    lamplighter_config::cstr(root)));
                return RecovStatus::Error;
            }
        }
        let mode = if a.has(ATTR_INDEX_MODE) {
            a.mode
        } else if let Some(st) = &bk.st {
            st.st_mode
        } else {
            0o640
        };
        if a.has(lamplighter_config::attrs::ATTR_INDEX_STRIPE_INFO) {
            // (C ignores its result: the copy fails next if it did)
            let _ = lamplighter_listmgr::lustre::create_striped(log, fspath, &a.stripe_info, false);
            *set_mode = true;
        } else {
            let cp = c(fspath);
            // SAFETY: creat(2) on a C string, the descriptor closed
            let fd = unsafe { libc::creat(cp.as_ptr(), (mode & 0o7777) as libc::mode_t) };
            if fd < 0 {
                logs::display(log, LVL_CRIT, TAG, &cat!(b"ERROR: couldn't create '", fspath,
                    format!("': {}", crate::strerror(errno())).as_bytes()));
                return RecovStatus::Error;
            }
            unsafe { libc::close(fd) };
        }
        let cf = c(fspath);
        let restore_times = |what: &str, at: i64, mt: i64| {
            logs::display(log, LVL_FULL, TAG, &cat!(format!("Restoring times from {what} for '").as_bytes(), fspath,
                format!("': atime={at}, mtime={mt}").as_bytes()));
            let tb = libc::utimbuf { actime: at as libc::time_t, modtime: mt as libc::time_t };
            // SAFETY: utime(2) on a C string
            if unsafe { libc::utime(cf.as_ptr(), &tb) } != 0 {
                logs::display(log, LVL_MAJOR, TAG, &cat!(b"Warning: couldn't restore times for '", fspath,
                    format!("': {}", crate::strerror(errno())).as_bytes()));
            }
        };
        if let Some(st) = bk.st {
            // the recovery action: from the backend's copy (fullpath) to
            // the file (targetpath), "copyback" (and "compress")
            let mut params = crate::run::ParamTable::new();
            params.set(b"copyback", b"1");
            if bk.compressed {
                params.set(b"compress", b"1");
            }
            let old_size = (!bk.compressed).then(|| std::mem::replace(&mut a.size, st.st_size as u64));
            params.set(b"targetpath", fspath);
            let saved = std::mem::replace(&mut a.fullpath, bkpath.to_vec());
            let had_path = a.has(ATTR_INDEX_FULLPATH);
            a.mask.set_index(ATTR_INDEX_FULLPATH);
            let rc = recovery(env, smi, recovery_action, old_id, a, &params);
            if let Some(s) = old_size {
                a.size = s;
            }
            a.fullpath = saved;
            if !had_path {
                a.mask.std &= !(1 << ATTR_INDEX_FULLPATH);
            }
            if rc != 0 {
                return RecovStatus::Error;
            }
            restore_times("backend", st.st_atime, st.st_mtime);
        } else if a.has(ATTR_INDEX_LAST_MOD) {
            let mt = a.last_mod as i64;
            let at = if a.has(lamplighter_config::attrs::ATTR_INDEX_LAST_ACCESS) { a.last_access as i64 } else { mt };
            restore_times("DB", at, mt);
        }
        if bk.no_copy { RecovStatus::FileEmpty } else { RecovStatus::FileOk }
    }

    /// action_helper(recovery_action, "recover"): the configured copy, or
    /// a command
    fn recovery(env: &UndelEnv, smi: &SmInstance, action: &lamplighter_config::policies::Action, id: &EntryId,
                a: &mut AttrSet, params: &crate::run::ParamTable) -> i32 {
        use lamplighter_config::policies::Action;
        let log = env.log;
        match action {
            Action::Command(cmd) => {
                let user = |k: &[u8]| params.get(k);
                let ctx = lamplighter_tools::exec::SubstCtx { log, reg: env.schema.reg, id: Some(id), attrs: Some(a),
                    addl: &[], fsname: env.fsname, fs_path: env.fs_path, cfg_path: env.cfg_path, user: Some(&user),
                    smi: Some(smi.smi_index) };
                let c = match lamplighter_tools::exec::subst_shell_params(&ctx, cmd, "command") {
                    Ok(c) => c,
                    Err(rc) => return rc,
                };
                if log.debug_level() >= DBG {
                    logs::display(log, DBG, "run_command", &cat!(format!("{}: recover action: cmd(", id.to_str())
                        .as_bytes(), c.join(&b' '), b")"));
                }
                let l2 = log.clone();
                lamplighter_tools::exec::execute_shell_command_cb(log, &c,
                    &mut |stream, line| lamplighter_tools::exec::cb_stderr_to_log(&l2, DBG, stream, line))
            }
            Action::Function(f) => {
                logs::display(log, DBG, "action_helper",
                    &cat!(format!("{}: recover action: ", id.to_str()).as_bytes(), f));
                let extra = match f.as_slice() {
                    b"common.copy" => 0,
                    b"common.sendfile" => crate::actions::CP_USE_SENDFILE,
                    b"common.gzip" => crate::actions::CP_COMPRESS,
                    _ => {
                        // (the recovery copies data back: other functions
                        // are not translated for it)
                        logs::display(log, LVL_CRIT, TAG, &cat!(b"Unsupported recovery_action '", f.as_slice(),
                            b"': common.copy, common.sendfile, common.gzip or a command expected"));
                        return -libc::ENOTSUP;
                    }
                };
                let copier = crate::actions::Copier { log, fs_path: env.fs_path };
                let mut after = crate::run::PostAction::None;
                copier.common_copy(a, params, &mut after, extra)
            }
            Action::None => {
                logs::display(log, DBG, "action_helper", format!("recover({}): noop", id.to_str()).as_bytes());
                0
            }
            Action::Unset => {
                logs::display(log, LVL_EVENT, "action_helper",
                    format!("recover({}): no action specified", id.to_str()).as_bytes());
                0
            }
        }
    }

    /// backup_recover: a removed entry recovered from the backend (a
    /// directory or a link made again, a file copied back), its owner and
    /// mode set, then its copy renamed after its new FID; `already`: only
    /// that renaming (lamplighter-rebind). (C: a directory that existed
    /// already, or a striped file, had its mode set to 0, an uninitialized
    /// variable's; the mode is the entry's. A link's content was stored
    /// empty in the database; it is the link's. A failed rebind returned
    /// its error as a status, which lamplighter-rebind printed as
    /// "ERROR: unexpected status" and counted a success; it is an error.)
    pub(crate) fn recover(env: &UndelEnv, si: u32, old_id: Option<&EntryId>, old: &AttrSet, new_id: &mut EntryId,
                          new: &mut AttrSet, already: bool) -> RecovStatus {
        let log = env.log;
        let smi = env.schema.reg.smi(si);
        let cfg = &env.sm_cfgs[si as usize];
        let c0 = cfg_of(cfg);
        let oid = old_id.copied().unwrap_or_default();
        let mut a = old.clone();
        let valid = |x: &AttrSet| x.has(ATTR_INDEX_FULLPATH) && !lamplighter_config::cstr(&x.fullpath).is_empty();
        let fspath = if already && valid(new) {
            lamplighter_config::cstr(&new.fullpath).to_vec()
        } else if valid(&a) {
            lamplighter_config::cstr(&a.fullpath).to_vec()
        } else {
            logs::display(log, LVL_MAJOR, TAG, format!("Missing mandatory attribute 'fullpath' for recover entry {}",
                oid.to_str()).as_bytes());
            return RecovStatus::Error;
        };
        let bkpath = match bk_path_of(smi, &a) {
            Some(p) => p.to_vec(),
            None => {
                let lvl = if a.has(ATTR_INDEX_TYPE) && lamplighter_config::cstr(&a.type_).eq_ignore_ascii_case(b"file") {
                    LVL_EVENT
                } else {
                    LVL_VERB
                };
                let p = backend_path_for(log, smi, &c0, &oid, env.fs_path, &a, false);
                logs::display(log, lvl, TAG, &cat!(b"No backend path is set for '", fspath.as_slice(),
                    b"', guess it could be '", p.as_slice(), b"'"));
                p
            }
        };
        if already {
            return match rebind(env, smi, cfg, &fspath, &bkpath, new_id) {
                Ok(p) => {
                    set_bkpath(smi, new, &p);
                    RecovStatus::FileOk
                }
                Err(_) => RecovStatus::Error,
            };
        }
        let mut bk = BkState { st: None, compressed: false, no_copy: false };
        if !a.has(ATTR_INDEX_TYPE) {
            let (r, z) = bk_lstat(&bkpath, true);
            bk.compressed = z;
            let st = match r {
                Ok(st) => st,
                Err(e) => {
                    logs::display(log, LVL_MAJOR, TAG, &cat!(format!("Cannot restore entry {}: '", oid.to_str()).as_bytes(),
                        bkpath.as_slice(), b"' not found in backend."));
                    return if e == libc::ENOENT { RecovStatus::NoBackup } else { RecovStatus::Error };
                }
            };
            bk.st = Some(st);
            match lamplighter_listmgr::attrset::mode2type(st.st_mode) {
                Some(t) => {
                    a.type_ = t.as_bytes().to_vec();
                    a.mask.set_index(ATTR_INDEX_TYPE);
                }
                None => {
                    logs::display(log, LVL_MAJOR, TAG, &cat!(bkpath.as_slice(), b" has unsupported type"));
                    return RecovStatus::NoBackup;
                }
            }
        }
        // the parent directory, in the filesystem
        let pdir = dirname(&fspath);
        if mkdir_recurse_clone(log, c0.root, env.fs_path, &pdir, true) != 0 {
            return RecovStatus::Error;
        }
        let parent_id = match env.fs.path2id(log, &pdir) {
            Ok(p) => p,
            Err(_) => return RecovStatus::Error,
        };
        let t = lamplighter_config::cstr(&a.type_).to_ascii_lowercase();
        let mut set_mode = false;
        let mut link = Vec::new();
        let mut status = match t.as_slice() {
            b"dir" => recov_dir(log, &fspath, &a, &mut set_mode),
            b"symlink" => {
                let (s, l) = recov_symlink(log, &bkpath, &fspath, &a);
                link = l;
                s
            }
            b"file" => recov_file(env, smi, cfg, &oid, &bkpath, &fspath, &mut a, &mut set_mode, &mut bk),
            _ => {
                logs::display(log, LVL_CRIT, TAG, &cat!(b"Error: cannot restore entries with type '",
                    lamplighter_config::cstr(&a.type_), b"' (", fspath.as_slice(), b")"));
                return RecovStatus::NoBackup;
            }
        };
        if !matches!(status, RecovStatus::NonFile | RecovStatus::FileOk | RecovStatus::FileEmpty) {
            return status;
        }
        // the mode to set: the entry's, else the copy's, else the default
        let mode_create = if a.has(ATTR_INDEX_MODE) {
            a.mode
        } else if let Some(st) = &bk.st {
            st.st_mode
        } else if t == b"dir" {
            0o750
        } else {
            0o640
        };
        let cf = c(&fspath);
        if a.has(ATTR_INDEX_UID) || a.has(ATTR_INDEX_GID) {
            let (uid, gid) = crate::restore::ids_of_tag(log, TAG, &a, env.numbers, true);
            logs::display(log, LVL_FULL, TAG, &cat!(b"Restoring owner/group for '", fspath.as_slice(),
                format!("': uid={uid}, gid={gid}").as_bytes()));
            // SAFETY: lchown(2) on a C string
            if unsafe { libc::lchown(cf.as_ptr(), uid, gid) } != 0 {
                logs::display(log, LVL_MAJOR, TAG, &cat!(b"Warning: cannot set owner/group for '", fspath.as_slice(),
                    format!("': {}", crate::strerror(errno())).as_bytes()));
            } else if !set_mode && mode_create & 0o7000 != 0 {
                // (chown may clear the special bits)
                set_mode = true;
            }
        }
        if set_mode && t != b"symlink" {
            logs::display(log, LVL_FULL, TAG, &cat!(b"Restoring mode for '", fspath.as_slice(),
                format!("': mode={:#o}", mode_create & 0o7777).as_bytes()));
            // SAFETY: chmod(2) on a C string
            if unsafe { libc::chmod(cf.as_ptr(), (mode_create & 0o7777) as libc::mode_t) } != 0 {
                logs::display(log, LVL_MAJOR, TAG, &cat!(b"Warning: couldn't restore mode for '", fspath.as_slice(),
                    format!("': {}", crate::strerror(errno())).as_bytes()));
            }
        }
        let st_dest = match lstat(&fspath) {
            Ok(st) => st,
            Err(e) => {
                logs::display(log, LVL_CRIT, TAG, &cat!(b"ERROR: lstat() failed on restored entry '", fspath.as_slice(),
                    format!("': {}", crate::strerror(e)).as_bytes()));
                return RecovStatus::Error;
            }
        };
        let is_dir = st_dest.st_mode & libc::S_IFMT == libc::S_IFDIR;
        if !is_dir {
            logs::display(log, DBG, TAG, format!("old size: {}, bk size: {}, fs size: {}",
                if a.has(ATTR_INDEX_SIZE) { a.size } else { 0 }, bk.st.map_or(0, |s| s.st_size), st_dest.st_size)
                .as_bytes());
            if a.has(ATTR_INDEX_SIZE) && st_dest.st_size as u64 != a.size {
                if !bk.compressed {
                    logs::display(log, LVL_MAJOR, TAG, &cat!(fspath.as_slice(), format!(": the restored size ({}) is \
                        different from the last known size in filesystem ({}): it may have been modified in filesystem \
                        after the last backup.", st_dest.st_size, a.size).as_bytes()));
                    status = RecovStatus::FileDelta;
                } else {
                    status = RecovStatus::FileOk;
                }
            }
        }
        // the new entry's attributes
        *new = AttrSet::default();
        lamplighter_listmgr::attrset::stat2attrs(&st_dest, new, env.numbers, env.only_atime);
        new.fullpath = fspath.clone();
        new.mask.set_index(ATTR_INDEX_FULLPATH);
        *new_id = match env.fs.path2id(log, &fspath) {
            Ok(id) => id,
            Err(_) => return RecovStatus::Error,
        };
        new.parent_id = parent_id;
        new.mask.set_index(ATTR_INDEX_PARENT_ID);
        if let Some(i) = fspath.iter().rposition(|&x| x == b'/') {
            if i + 1 < fspath.len() {
                new.name = fspath[i + 1..].to_vec();
                new.mask.set_index(ATTR_INDEX_NAME);
            }
        }
        if !new.has(ATTR_INDEX_TYPE) || lamplighter_config::cstr(&new.type_) == b"file" {
            if let Ok((si, items)) = lamplighter_listmgr::lustre::stripe_by_path(log, &fspath) {
                new.stripe_info = si;
                new.stripe_items = items;
                new.mask.set_index(lamplighter_config::attrs::ATTR_INDEX_STRIPE_INFO);
                new.mask.set_index(lamplighter_config::attrs::ATTR_INDEX_STRIPE_ITEMS);
            }
        }
        let is_lnk = st_dest.st_mode & libc::S_IFMT == libc::S_IFLNK;
        if is_lnk {
            new.link = link;
            new.mask.set_index(ATTR_INDEX_LINK);
        }
        let is_reg = st_dest.st_mode & libc::S_IFMT == libc::S_IFREG;
        if !bk.no_copy && (is_reg || is_lnk) {
            set_status_attr(smi, new, SYNCHRO);
            let p = backend_path_for(log, smi, &cfg_z(cfg, bk.compressed), new_id, env.fs_path, new, true);
            set_bkpath(smi, new, &p);
            if create_parent_in_backend(log, cfg, env.fs_path, &p) != 0 {
                return RecovStatus::Error;
            }
            if p != bkpath {
                logs::display(log, DBG, TAG, &cat!(b"Moving the entry in backend: '", bkpath.as_slice(), b"'->'",
                    p.as_slice(), b"'"));
                let (co, cn) = (c(&bkpath), c(&p));
                // SAFETY: rename(2) on C strings
                if unsafe { libc::rename(co.as_ptr(), cn.as_ptr()) } != 0 {
                    logs::display(log, LVL_MAJOR, TAG, &cat!(b"Could not move entry in backend ('", bkpath.as_slice(),
                        b"'->'", p.as_slice(), format!("'): {}", crate::strerror(errno())).as_bytes()));
                    set_bkpath(smi, new, &bkpath);
                }
            }
        }
        status
    }
}
