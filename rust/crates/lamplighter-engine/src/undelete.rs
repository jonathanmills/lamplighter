// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood v3 (CEA): src/modules/lhsm.c (lhsm_undelete,
// lhsm_rebind), src/common/rbh_misc.c (rbh_attrs2stat) and the status
// managers' undelete_func interface (src/include/status_manager.h); the
// backup status manager's (backup_recover, backup_rebind) is in
// status.rs, beside its other functions (Copyright (C) CEA/DAM, CeCILL-C).

//! Stage 7: the status managers' undelete functions, which
//! lamplighter-undelete runs to bring a removed entry back (lhsm: the file
//! imported as released, then bound again to its copy in the archive;
//! backup: the entry recovered from the backend), and lamplighter-rebind
//! to bind an entry to another copy ("already recovered").

use lamplighter_config::logs::LogState;
use lamplighter_config::smcfg::SmConfig;
use lamplighter_listmgr::attrset::AttrSet;
use lamplighter_listmgr::fsinfo::{EntryId, FsInfo};

/// recov_status_t
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecovStatus {
    FileOk = 0,
    FileDelta = 1,
    FileEmpty = 2,
    NonFile = 3,
    NoBackup = 4,
    Error = 5,
}

/// RS_COUNT
pub const RS_COUNT: usize = 6;

/// What the undelete functions use of the configuration and the
/// filesystem
pub struct UndelEnv<'a> {
    pub log: &'a LogState,
    pub schema: &'a lamplighter_listmgr::schema::Schema<'a>,
    pub sm_cfgs: &'a [SmConfig],
    pub fs: &'a FsInfo,
    /// global_config.fs_path
    pub fs_path: &'a [u8],
    pub fsname: &'a [u8],
    pub cfg_path: &'a [u8],
    /// global_config.uid_gid_as_numbers
    pub numbers: bool,
    pub only_atime: bool,
}

/// Whether a status manager has an undelete function (lhsm in builds
/// with it, backup in Lustre builds with FIDs, as the C modules)
pub fn can_undelete(sm_name: &str) -> bool {
    match sm_name {
        "lhsm" => cfg!(feature = "lhsm"),
        "backup" => cfg!(all(feature = "lustre", feature = "fid")),
        _ => false,
    }
}

/// smi->sm->undelete_func: the removed entry `old` (its id, when known)
/// brought back, its new id and attributes in `new_id` and `new`;
/// `already`: another tool recovered it, only bind it to the archive
pub fn undelete(env: &UndelEnv, smi: u32, old_id: Option<&EntryId>, old: &AttrSet, new_id: &mut EntryId,
                new: &mut AttrSet, already: bool) -> RecovStatus {
    let name = env.schema.reg.smi(smi).sm.name;
    let _ = (&old_id, &old, &new_id, &new, already);
    match name {
        #[cfg(feature = "lhsm")]
        "lhsm" => lhsm::undelete(env, smi, old_id, old, new_id, new, already),
        #[cfg(all(feature = "lustre", feature = "fid"))]
        "backup" => crate::status::backup::recover(env, smi, old_id, old, new_id, new, already),
        other => unreachable!("{other} has no undelete function"),
    }
}

/// rbh_attrs2stat: the stat of an entry as the database knows it
/// (defaults: mode 0600 for a file, 0700 else; one link; root; size 0;
/// times: now)
pub fn attrs2stat(log: &LogState, a: &AttrSet, numbers: bool) -> libc::stat {
    use lamplighter_config::attrs::*;
    // SAFETY: a plain C struct, zeroed
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    st.st_mode = if a.has(ATTR_INDEX_MODE) {
        a.mode as libc::mode_t
    } else if a.has(ATTR_INDEX_TYPE) && lamplighter_config::cstr(&a.type_) == b"file" {
        0o600
    } else {
        0o700
    };
    st.st_nlink = if a.has(ATTR_INDEX_NLINK) { a.nlink as libc::nlink_t } else { 1 };
    let (uid, gid) = crate::restore::ids_of_tag(log, "rbh_attrs2stat", a, numbers, true);
    st.st_uid = if uid == libc::uid_t::MAX && !(numbers && a.has(ATTR_INDEX_UID)) { 0 } else { uid };
    st.st_gid = if gid == libc::gid_t::MAX && !(numbers && a.has(ATTR_INDEX_GID)) { 0 } else { gid };
    st.st_size = if a.has(ATTR_INDEX_SIZE) { a.size as libc::off_t } else { 0 };
    let now = crate::now();
    st.st_atime = if a.has(ATTR_INDEX_LAST_ACCESS) { a.last_access as libc::time_t } else { now as libc::time_t };
    st.st_mtime = if a.has(ATTR_INDEX_LAST_MOD) { a.last_mod as libc::time_t } else { now as libc::time_t };
    st.st_ctime = if a.has(ATTR_INDEX_LAST_MDCHANGE) { a.last_mdchange as libc::time_t } else { now as libc::time_t };
    st
}

#[cfg_attr(not(feature = "lhsm"), allow(dead_code))]
/// The text of a status manager attribute ("<instance>.<name>") in `a`
pub(crate) fn sm_attr_text<'x>(env: &UndelEnv, smi: u32, a: &'x AttrSet, name: &[u8]) -> Option<&'x [u8]> {
    match env.schema.reg.attr_get(env.log, Some(smi), name)? {
        lamplighter_config::smi::SmAttr::Info { index, .. } => a.sm_info_of(index).map(lamplighter_config::cstr),
        lamplighter_config::smi::SmAttr::Status { smi } => a.status_of(smi),
    }
}

#[cfg_attr(not(feature = "lhsm"), allow(dead_code))]
fn strerror(e: i32) -> String {
    crate::strerror(e)
}

#[cfg_attr(not(feature = "lhsm"), allow(dead_code))]
fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// The Lustre/HSM status manager's undelete (lhsm.c)
#[cfg(feature = "lhsm")]
mod lhsm {
    use super::*;
    use lamplighter_config::attrs::{ATTR_INDEX_FULLPATH, ATTR_INDEX_TYPE};
    use lamplighter_config::cat;
    use lamplighter_config::logs;
    use lamplighter_config::logs::{LVL_CRIT, LVL_DEBUG, LVL_EVENT, LVL_MAJOR};
    use std::ffi::CString;

    const TAG: &str = "lhsm";
    const DEFAULT_ARCHIVE_ID: u32 = 0;
    const UUID_XATTR_STRLEN: usize = 36;
    /// lhsm_cfg_set_default's rebind_cmd
    const DEFAULT_REBIND_CMD: &[&[u8]] = &[b"lhsmtool_posix", b"--archive={archive_id}", b"--rebind", b"{oldfid}",
                                          b"{newfid}", b"{fsroot}"];

    #[link(name = "lustreapi")]
    extern "C" {
        #[allow(clippy::too_many_arguments)]
        fn llapi_hsm_import(dst: *const libc::c_char, archive: libc::c_int, st: *const libc::stat,
                            stripe_size: libc::c_ulonglong, stripe_offset: libc::c_int, stripe_count: libc::c_int,
                            stripe_pattern: libc::c_int, pool_name: *mut libc::c_char, newfid: *mut EntryId)
                            -> libc::c_int;
    }

    fn c(p: &[u8]) -> CString {
        CString::new(lamplighter_config::cstr(p)).unwrap_or_default()
    }

    fn cfg_of<'x>(env: &'x UndelEnv, smi: u32) -> (Vec<Vec<u8>>, &'x [u8]) {
        match env.sm_cfgs.get(smi as usize) {
            Some(SmConfig::Lhsm { rebind_cmd, uuid_xattr, .. }) => (
                rebind_cmd.clone().unwrap_or_else(|| DEFAULT_REBIND_CMD.iter().map(|w| w.to_vec()).collect()),
                lamplighter_config::cstr(uuid_xattr)),
            _ => (DEFAULT_REBIND_CMD.iter().map(|w| w.to_vec()).collect(), b""),
        }
    }

    fn nobrace(id: &EntryId) -> String {
        id.to_str().trim_start_matches('[').trim_end_matches(']').to_string()
    }

    /// lhsm_rebind: the configured rebind command, which binds the old
    /// entry's copy in the archive to the new entry; 0, or its error
    pub(super) fn rebind(env: &UndelEnv, smi: u32, old_id: Option<&EntryId>, new_id: Option<&EntryId>,
                         new: &AttrSet, archive_id: u32) -> i32 {
        let log = env.log;
        let (Some(old_id), Some(new_id)) = (old_id, new_id) else {
            logs::display(log, LVL_CRIT, TAG, b"Missing mandatory old/new fid argument for rebind operation");
            return -libc::EINVAL;
        };
        logs::display(log, LVL_EVENT, TAG, format!("Rebinding {} to {} in archive", old_id.to_str(), new_id.to_str())
            .as_bytes());
        let (cmd, _) = cfg_of(env, smi);
        let params: Vec<(&[u8], Vec<u8>)> = vec![(b"archive_id", archive_id.to_string().into_bytes()),
            (b"oldfid", nobrace(old_id).into_bytes()), (b"newfid", nobrace(new_id).into_bytes())];
        let user = |name: &[u8]| params.iter().rev().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone());
        let ctx = lamplighter_tools::exec::SubstCtx { log, reg: env.schema.reg, id: Some(new_id), attrs: Some(new), addl: &[],
            fsname: env.fsname, fs_path: env.fs_path, cfg_path: env.cfg_path, user: Some(&user), smi: Some(smi) };
        let c = match lamplighter_tools::exec::subst_shell_params(&ctx, &cmd, "rebind command") {
            Ok(c) => c,
            Err(rc) => {
                logs::display(log, LVL_MAJOR, TAG, &cat!(b"Invalid rebind command: ", cmd.join(&b' ')));
                return rc;
            }
        };
        if log.debug_level() >= LVL_EVENT {
            logs::display(log, LVL_EVENT, TAG, &cat!(b"Executing rebind command: ", c.join(&b' ')));
        }
        let l2 = log.clone();
        lamplighter_tools::exec::execute_shell_command_cb(log, &c,
            &mut |stream, line| lamplighter_tools::exec::cb_stderr_to_log(&l2, LVL_DEBUG, stream, line))
    }

    /// lhsm_undelete: the file created again in the 'released' state
    /// (llapi_hsm_import), its UUID set back, then bound to its copy in
    /// the archive (unless the UUID does it)
    pub(super) fn undelete(env: &UndelEnv, smi: u32, old_id: Option<&EntryId>, old: &AttrSet, new_id: &mut EntryId,
                           new: &mut AttrSet, already: bool) -> RecovStatus {
        let log = env.log;
        // Lustre/HSM only archives files
        if old.has(ATTR_INDEX_TYPE) && lamplighter_config::cstr(&old.type_) != b"file" {
            return RecovStatus::NoBackup;
        }
        let st = attrs2stat(log, old, env.numbers);
        if !old.has(ATTR_INDEX_FULLPATH) {
            logs::display(log, LVL_MAJOR, TAG, b"Missing mandatory parameter 'fullpath' to import the file.");
            return RecovStatus::Error;
        }
        let path = lamplighter_config::cstr(&old.fullpath).to_vec();
        let archive_id = sm_attr_text(env, smi, old, b"lhsm.archive_id")
            .and_then(|v| String::from_utf8_lossy(v).trim().parse::<u32>().ok())
            .unwrap_or(DEFAULT_ARCHIVE_ID);
        let uuid = sm_attr_text(env, smi, old, b"lhsm.uuid").map(|u| u.to_vec());
        if !already {
            let rc = crate::restore::create_parent_of(log, env.fs_path, &path);
            if rc != 0 && rc != -libc::EEXIST {
                logs::display(log, LVL_CRIT, TAG, &cat!(b"Failed to create parent directory for file '", path.as_slice(),
                    format!("': {}", strerror(-rc)).as_bytes()));
                return RecovStatus::Error;
            }
            let cp = c(&path);
            // SAFETY: a C string, the stat above and the FID out
            let rc = unsafe { llapi_hsm_import(cp.as_ptr(), archive_id as libc::c_int, &st, 0, -1, 0, 0,
                std::ptr::null_mut(), new_id) };
            if rc != 0 {
                logs::display(log, LVL_CRIT, TAG, &cat!(b"Failed to import file '", path.as_slice(),
                    format!("': {}", strerror(-rc)).as_bytes()));
                return RecovStatus::Error;
            }
        }
        let (_, xattr) = cfg_of(env, smi);
        let has_uuid = !xattr.is_empty();
        if has_uuid && uuid.is_none() {
            logs::display(log, LVL_CRIT, TAG, &cat!(b"WARNING: restoring entry '", path.as_slice(),
                b"' without UUID. Will try rebind instead."));
        }
        if let Some(u) = &uuid {
            logs::display(log, LVL_DEBUG, TAG, &cat!(b"Setting xattr ", xattr, b"='", u.as_slice(), b"' on '",
                path.as_slice(), b"'"));
            // (C writes UUID_XATTR_STRLEN bytes, whatever the UUID's length:
            // past a shorter one's end. Its own bytes, at most that many.)
            let (cp, cn) = (c(&path), c(xattr));
            let n = u.len().min(UUID_XATTR_STRLEN);
            // SAFETY: C strings and our buffer
            if unsafe { libc::lsetxattr(cp.as_ptr(), cn.as_ptr(), u.as_ptr() as *const libc::c_void, n, 0) } != 0 {
                logs::display(log, LVL_CRIT, TAG, &cat!(b"Failed to set UUID for file '", path.as_slice(),
                    format!("': {}", strerror(errno())).as_bytes()));
                return RecovStatus::Error;
            }
        }
        let cp = c(&path);
        // SAFETY: lstat(2) into a zeroed buffer
        let mut nst: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::lstat(cp.as_ptr(), &mut nst) } != 0 {
            logs::display(log, LVL_CRIT, TAG, &cat!(b"Failed to stat imported file '", path.as_slice(),
                format!("': {}", strerror(errno())).as_bytes()));
            return RecovStatus::Error;
        }
        lamplighter_listmgr::attrset::stat2attrs(&nst, new, env.numbers, env.only_atime);
        if !has_uuid || uuid.is_none() {
            let rc = rebind(env, smi, old_id, Some(new_id), new, archive_id);
            if rc != 0 {
                logs::display(log, LVL_CRIT, TAG, format!("Failed to rebind entry in backend: {}",
                    if rc < 0 { strerror(-rc) } else { "command failed".to_string() }).as_bytes());
                return RecovStatus::Error;
            }
        }
        RecovStatus::FileOk
    }
}
