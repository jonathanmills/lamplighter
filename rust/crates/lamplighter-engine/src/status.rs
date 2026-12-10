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

    /// get_orig_dir_md(TO_BACKEND): the metadata of the filesystem's
    /// directory that a backend directory copies
    fn orig_dir_md(log: &LogState, root: &[u8], fs_path: &[u8], dir: &[u8]) -> Option<libc::stat> {
        let rel = relative_path(log, dir, root)?;
        let orig = cat!(fs_path, b"/", rel);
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

    /// mkdir(2) of a backend directory, with its filesystem directory's
    /// mode and owner when there is one
    fn mkdir_clone(log: &LogState, root: &[u8], fs_path: &[u8], dir: &[u8], default_mode: u32) -> i32 {
        let orig = orig_dir_md(log, root, fs_path, dir);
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

    /// create_parent_in_backend (mkdir_recurse_clone_attrs, TO_BACKEND):
    /// the backend directories above `child`, with the modes and owners of
    /// the filesystem's
    pub(crate) fn create_parent_in_backend(log: &LogState, cfg: &SmConfig, fs_path: &[u8], child: &[u8]) -> i32 {
        let root = cfg_of(cfg).root;
        let dir = match child.iter().rposition(|&x| x == b'/') {
            None => b".".to_vec(),
            Some(0) => b"/".to_vec(),
            Some(i) => child[..i].to_vec(),
        };
        if !dir.starts_with(root) {
            logs::display(log, LVL_MAJOR, TAG, &cat!(b"Error: '", dir.as_slice(), b"' is not under backend root '", root,
                b"'"));
            return -libc::EINVAL;
        }
        let rest = &dir[root.len()..];
        if rest.is_empty() {
            return 0;
        }
        if rest[0] != b'/' {
            logs::display(log, LVL_MAJOR, TAG, &cat!(b"Error: '", dir.as_slice(), b"' is not under backend root '", root,
                b"'"));
            return -libc::EINVAL;
        }
        let mut pos = root.len() + 1;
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
                    let rc = mkdir_clone(log, root, fs_path, part, 0o750);
                    if rc != 0 {
                        return rc;
                    }
                }
            }
            pos += o + 1;
        }
        mkdir_clone(log, root, fs_path, &dir, 0o750)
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
}
