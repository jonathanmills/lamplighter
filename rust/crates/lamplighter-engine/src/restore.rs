// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/common/rbh_misc.c (create_from_attrs,
// ApplyAttrs, relative_path, mkdir_recurse, create_parent_of) and
// src/common/lustre_tools.c (CreateWithoutStripe, CreateStriped)
// (Copyright (C) CEA/DAM, CeCILL-C).

//! Entries made again, or set back, from what the database knows (stage
//! 7: lamplighter-diff's --apply=fs, lamplighter-undelete).
//!
//! One change from C (the safety rule of doc/RUST-POLICY-RUNS.md):
//! lamplighter-diff --apply=fs removed what the path named; here an entry
//! is removed only if the path still names the entry the scan saw (its
//! identity read in its directory, the removal relative to it).

use lamplighter_config::attrs::*;
use lamplighter_config::cat;
use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_FULL, LVL_MAJOR};
use lamplighter_listmgr::attrset::{stat2attrs, AttrSet};
use lamplighter_listmgr::fsinfo::{EntryId, FsInfo};

const CREAT_TAG: &str = "Create";
const MKDIR_TAG: &str = "Mkdir";
const APPLY_TAG: &str = "ChgAttr";

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn cpath(p: &[u8]) -> std::ffi::CString {
    std::ffi::CString::new(lamplighter_config::cstr(p)).unwrap_or_default()
}

/// relative_path: `full` below `root`, or None (logged)
pub fn relative_path(log: &LogState, full: &[u8], root: &[u8]) -> Option<Vec<u8>> {
    let (full, root) = (lamplighter_config::cstr(full), lamplighter_config::cstr(root));
    if full == root {
        return Some(Vec::new());
    }
    let mut r = root.to_vec();
    if r.len() > 1 && r.last() != Some(&b'/') {
        r.push(b'/');
    }
    if !full.starts_with(&r) {
        logs::display(log, LVL_MAJOR, "RelPath", &cat!(b"ERROR: file path '", full,
            b"' is not under filesystem root '", r, b"'"));
        return None;
    }
    Some(full[r.len()..].to_vec())
}

/// mkdir_recurse: the directories down to `full`, under the filesystem's
/// root only; 0 or -EEXIST, or an error
fn mkdir_recurse(log: &LogState, fs_path: &[u8], full: &[u8], mode: u32) -> i32 {
    let fs = lamplighter_config::cstr(fs_path);
    let mk = |level: i32, msg: &[u8]| logs::display(log, level, MKDIR_TAG, msg);
    if !full.starts_with(fs) {
        mk(LVL_MAJOR, &cat!(b"Error: '", full, b"' in not under filesystem root '", fs, b"'"));
        return -libc::EINVAL;
    }
    let rest = &full[fs.len()..];
    if rest.is_empty() {
        return -libc::EEXIST;
    }
    if rest[0] != b'/' {
        mk(LVL_MAJOR, &cat!(b"Error: '", full, b"' in not under filesystem root '", fs, b"'"));
        return -libc::EINVAL;
    }
    let mut pos = fs.len() + 1;
    while let Some(o) = full[pos..].iter().position(|&c| c == b'/') {
        let part = &full[..pos + o];
        let cp = cpath(part);
        // SAFETY: lstat(2) and mkdir(2) on a NUL-terminated path
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::lstat(cp.as_ptr(), &mut st) } != 0 && errno() == libc::ENOENT {
            mk(LVL_FULL, &cat!(b"mkdir(", part, b")"));
            if unsafe { libc::mkdir(cp.as_ptr(), mode as libc::mode_t) } != 0 && errno() != libc::EEXIST {
                let e = errno();
                mk(LVL_CRIT, &cat!(b"mkdir(", part, format!(") failed: {}", crate::strerror(e)).as_bytes()));
                return -e;
            }
        }
        pos += o + 1;
    }
    mk(LVL_FULL, &cat!(b"mkdir(", full, b")"));
    let cp = cpath(full);
    // SAFETY: mkdir(2) on a NUL-terminated path
    if unsafe { libc::mkdir(cp.as_ptr(), mode as libc::mode_t) } != 0 {
        let e = errno();
        if e == libc::EEXIST {
            return -libc::EEXIST;
        }
        mk(LVL_CRIT, &cat!(b"mkdir(", full, format!(") failed: {}", crate::strerror(e)).as_bytes()));
        return -e;
    }
    0
}

/// create_parent_of
pub(crate) fn create_parent_of(log: &LogState, fs_path: &[u8], child: &[u8]) -> i32 {
    let dir = match child.iter().rposition(|&c| c == b'/') {
        None => b".".to_vec(),
        Some(0) => b"/".to_vec(),
        Some(i) => child[..i].to_vec(),
    };
    mkdir_recurse(log, fs_path, &dir, 0o750)
}

/// The owner and group to set from the database's (-1: unchanged)
pub(crate) fn ids_of(log: &LogState, a: &AttrSet, numbers: bool, warn: bool) -> (libc::uid_t, libc::gid_t) {
    ids_of_tag(log, CREAT_TAG, a, numbers, warn)
}

/// ids_of, its warnings with this tag
pub(crate) fn ids_of_tag(log: &LogState, tag: &str, a: &AttrSet, numbers: bool, warn: bool) -> (libc::uid_t, libc::gid_t) {
    let mut uid = libc::uid_t::MAX;
    let mut gid = libc::gid_t::MAX;
    let mut buf = vec![0 as libc::c_char; 4096];
    if a.has(ATTR_INDEX_UID) {
        if numbers {
            uid = a.uid.num as libc::uid_t;
        } else {
            let n = cpath(&a.uid.txt);
            // SAFETY: getpwnam_r with valid buffers
            unsafe {
                let mut pw: libc::passwd = std::mem::zeroed();
                let mut r: *mut libc::passwd = std::ptr::null_mut();
                if libc::getpwnam_r(n.as_ptr(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut r) == 0 && !r.is_null() {
                    uid = pw.pw_uid;
                } else if warn {
                    logs::display(log, LVL_MAJOR, tag, &cat!(b"Warning: couldn't resolve uid for user '",
                        lamplighter_config::cstr(&a.uid.txt), b"'"));
                }
            }
        }
    }
    if a.has(ATTR_INDEX_GID) {
        if numbers {
            gid = a.gid.num as libc::gid_t;
        } else {
            let n = cpath(&a.gid.txt);
            // SAFETY: getgrnam_r with valid buffers
            unsafe {
                let mut gr: libc::group = std::mem::zeroed();
                let mut r: *mut libc::group = std::ptr::null_mut();
                if libc::getgrnam_r(n.as_ptr(), &mut gr, buf.as_mut_ptr(), buf.len(), &mut r) == 0 && !r.is_null() {
                    gid = gr.gr_gid;
                } else if warn {
                    logs::display(log, LVL_MAJOR, tag, &cat!(b"Warning: couldn't resolve gid for group '",
                        lamplighter_config::cstr(&a.gid.txt), b"'"));
                }
            }
        }
    }
    (uid, gid)
}

/// O_LOV_DELAY_CREATE (Lustre 2.4 and later)
#[cfg(feature = "lustre")]
const O_LOV_DELAY_CREATE: i32 = libc::O_NOCTTY | libc::O_ASYNC;

/// CreateWithoutStripe: a file with no objects yet (Lustre)
#[cfg(feature = "lustre")]
fn create_without_stripe(log: &LogState, path: &[u8], mode: u32, overwrite: bool) -> i32 {
    let p = cpath(path);
    // SAFETY: open(2) on a NUL-terminated path
    let fd = unsafe { libc::open(p.as_ptr(), libc::O_CREAT | O_LOV_DELAY_CREATE, mode as libc::c_uint) };
    if fd < 0 {
        let rc = -errno();
        if rc == -libc::EEXIST && overwrite {
            // SAFETY: unlink(2) on a NUL-terminated path
            if unsafe { libc::unlink(p.as_ptr()) } != 0 {
                let rc = -errno();
                logs::display(log, LVL_MAJOR, "CreateStriped", &cat!(b"Can't remove previous entry ", path,
                    format!(": {}", crate::strerror(-rc)).as_bytes()));
                return rc;
            }
            return create_without_stripe(log, path, mode, false);
        }
        logs::display(log, LVL_MAJOR, "CreateStriped", &cat!(b"Failed to create ", path,
            format!(" without striping information: {}", crate::strerror(-rc)).as_bytes()));
        return rc;
    }
    // SAFETY: a descriptor this function opened
    unsafe { libc::close(fd) };
    0
}

/// create_from_attrs: the entry the attributes describe, created at its
/// path (its parents first), with its owner, mode and times; its new id
/// and attributes. `setstripe`: with its stripes (Lustre), else none yet.
pub fn create_from_attrs(log: &LogState, fs_path: &[u8], fs: &FsInfo, a: &AttrSet, overwrite: bool, setstripe: bool,
                         numbers: bool) -> Result<(EntryId, AttrSet), i32> {
    if !a.has(ATTR_INDEX_FULLPATH) || !a.has(ATTR_INDEX_TYPE) {
        logs::display(log, LVL_MAJOR, CREAT_TAG, b"Missing mandatory attribute to create entry");
        return Err(-libc::EINVAL);
    }
    let path = lamplighter_config::cstr(&a.fullpath).to_vec();
    let cp = cpath(&path);
    let mut out = AttrSet::default();
    let rc = create_parent_of(log, fs_path, &path);
    if rc != 0 && rc != -libc::EEXIST {
        return Err(rc);
    }
    let ty = lamplighter_config::cstr(&a.type_).to_ascii_lowercase();
    let mut mode_create: u32 = 0;
    let mut set_mode = false;
    let mut link: Vec<u8> = Vec::new();
    if ty == b"dir" {
        // (C's default: 750, decimal)
        mode_create = if a.has(ATTR_INDEX_MODE) { a.mode as u32 } else { 750 };
        // SAFETY: mkdir(2) on a NUL-terminated path
        if unsafe { libc::mkdir(cp.as_ptr(), mode_create as libc::mode_t) } != 0 {
            let rc = -errno();
            if rc != -libc::EEXIST {
                return Err(rc);
            }
            set_mode = true;
        }
    } else if ty == b"symlink" {
        if !a.has(ATTR_INDEX_LINK) {
            logs::display(log, LVL_MAJOR, CREAT_TAG, b"Missing mandatory attribute 'link' to create link");
            return Err(-libc::EINVAL);
        }
        link = lamplighter_config::cstr(&a.link).to_vec();
        let target = cpath(&link);
        // SAFETY: symlink(2) on NUL-terminated paths
        if unsafe { libc::symlink(target.as_ptr(), cp.as_ptr()) } != 0 {
            let rc = -errno();
            // (C printed its still-empty link buffer here)
            logs::display(log, LVL_MAJOR, CREAT_TAG, &cat!(b"Error creating symlink ", path, b"->\"\" in filesystem: ",
                crate::strerror(-rc).as_bytes()));
            return Err(rc);
        }
    } else if ty == b"file" {
        mode_create = if a.has(ATTR_INDEX_MODE) { a.mode as u32 } else { 0o640 };
        #[allow(unused_mut)]
        let mut created = false;
        #[cfg(feature = "lustre")]
        {
            if setstripe {
                if a.has(ATTR_INDEX_STRIPE_INFO) {
                    let rc = lamplighter_listmgr::lustre::create_striped(log, &path, &a.stripe_info, overwrite);
                    if rc == 0 || rc == -libc::EEXIST {
                        created = true;
                        set_mode = true;
                    } else {
                        logs::display(log, LVL_MAJOR, CREAT_TAG,
                            b"setstripe failed: trying to create file with default striping");
                    }
                }
            } else {
                let rc = create_without_stripe(log, &path, mode_create & 0o7777, overwrite);
                if rc == 0 {
                    created = true;
                } else if rc == -libc::EEXIST {
                    created = true;
                    set_mode = true;
                } else {
                    logs::display(log, LVL_MAJOR, CREAT_TAG,
                        b"create(O_LOV_DELAY_CREATE) failed: trying to create file with default striping");
                }
            }
        }
        #[cfg(not(feature = "lustre"))]
        let _ = (overwrite, setstripe);
        if !created {
            // SAFETY: creat(2) on a NUL-terminated path
            let fd = unsafe { libc::creat(cp.as_ptr(), (mode_create & 0o7777) as libc::mode_t) };
            if fd < 0 {
                let rc = -errno();
                logs::display(log, LVL_CRIT, CREAT_TAG, &cat!(b"ERROR: couldn't create '", path, b"': ",
                    crate::strerror(-rc).as_bytes()));
                return Err(rc);
            }
            // SAFETY: a descriptor this function opened
            unsafe { libc::close(fd) };
        }
        if a.has(ATTR_INDEX_LAST_MOD) {
            let mtime = a.last_mod as libc::time_t;
            let atime = if a.has(ATTR_INDEX_LAST_ACCESS) { a.last_access as libc::time_t } else { mtime };
            logs::display(log, LVL_FULL, CREAT_TAG, &cat!(b"Restoring times for '", path,
                format!("': atime={atime}, mtime={mtime}").as_bytes()));
            let t = libc::utimbuf { actime: atime, modtime: mtime };
            // SAFETY: utime(2) on a NUL-terminated path
            if unsafe { libc::utime(cp.as_ptr(), &t) } != 0 {
                logs::display(log, LVL_MAJOR, CREAT_TAG, &cat!(b"Warning: couldn't restore times for '", path,
                    format!("': {}", crate::strerror(errno())).as_bytes()));
            }
        }
    } else {
        logs::display(log, LVL_CRIT, CREAT_TAG, &cat!(b"Error: cannot restore entries of type '", a.type_.as_slice(),
            b"' (", path, b")"));
        return Err(-libc::ENOTSUP);
    }
    if a.has(ATTR_INDEX_UID) || a.has(ATTR_INDEX_GID) {
        let (uid, gid) = ids_of(log, a, numbers, true);
        logs::display(log, LVL_FULL, CREAT_TAG, &cat!(b"Restoring owner/group for '", path,
            format!("': uid={uid}, gid={gid}").as_bytes()));
        // SAFETY: lchown(2) on a NUL-terminated path
        if unsafe { libc::lchown(cp.as_ptr(), uid, gid) } != 0 {
            logs::display(log, LVL_MAJOR, CREAT_TAG, &cat!(b"Warning: cannot set owner/group for '", path, b"': ",
                crate::strerror(errno()).as_bytes()));
        } else if !set_mode && mode_create & 0o7000 != 0 {
            // (chown may clear the special bits)
            set_mode = true;
        }
    }
    if set_mode {
        logs::display(log, LVL_FULL, CREAT_TAG, &cat!(b"Restoring mode for '", path,
            format!("': mode={:#o}", mode_create & 0o7777).as_bytes()));
        // SAFETY: chmod(2) on a NUL-terminated path
        if unsafe { libc::chmod(cp.as_ptr(), (mode_create & 0o7777) as libc::mode_t) } != 0 {
            logs::display(log, LVL_MAJOR, CREAT_TAG, &cat!(b"Warning: couldn't restore mode for '", path, b"': ",
                crate::strerror(errno()).as_bytes()));
        }
    }
    // the new entry's id and attributes
    // SAFETY: lstat(2) on a NUL-terminated path
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::lstat(cp.as_ptr(), &mut st) } != 0 {
        let rc = -errno();
        logs::display(log, LVL_CRIT, CREAT_TAG, &cat!(b"ERROR: lstat() failed on restored entry '", path, b"': ",
            crate::strerror(-rc).as_bytes()));
        return Err(rc);
    }
    let new_id = fs.path2id(log, &path)?;
    stat2attrs(&st, &mut out, numbers, false);
    out.fullpath = path.clone();
    out.mask.set_index(ATTR_INDEX_FULLPATH);
    if let Some(i) = path.iter().rposition(|&c| c == b'/') {
        out.name = path[i + 1..].to_vec();
        out.mask.set_index(ATTR_INDEX_NAME);
    }
    let now = crate::now() as u32;
    out.path_update = now;
    out.mask.set_index(ATTR_INDEX_PATH_UPDATE);
    out.md_update = now;
    out.mask.set_index(ATTR_INDEX_MD_UPDATE);
    if st.st_mode & libc::S_IFMT == libc::S_IFLNK {
        out.link = link;
        out.mask.set_index(ATTR_INDEX_LINK);
    }
    #[cfg(feature = "lustre")]
    if st.st_mode & libc::S_IFMT == libc::S_IFREG {
        if let Ok((info, items)) = lamplighter_listmgr::lustre::stripe_by_path(log, &path) {
            out.stripe_info = info;
            out.stripe_items = items;
            out.mask.set_index(ATTR_INDEX_STRIPE_INFO);
            out.mask.set_index(ATTR_INDEX_STRIPE_ITEMS);
        }
    }
    // (the parent: as create_parent_of found it)
    if let Some(i) = path.iter().rposition(|&c| c == b'/') {
        if let Ok(pid) = fs.path2id(log, if i == 0 { b"/" } else { &path[..i] }) {
            out.parent_id = pid;
            out.mask.set_index(ATTR_INDEX_PARENT_ID);
        }
    }
    Ok((new_id, out))
}

/// LOG_ATTR_CHANGE
fn log_change(log: &LogState, report: &dyn Fn(&[u8]), func: &str, args: &[u8], dry_run: bool, rc: i32) {
    if rc != 0 {
        logs::display(log, LVL_CRIT, APPLY_TAG, &cat!(format!("{func}(").as_bytes(), args,
            format!(") failed: {}", crate::strerror(rc)).as_bytes()));
    } else {
        report(&cat!(format!("{}{func}(", if dry_run { "(dry-run) " } else { "" }).as_bytes(), args, b")"));
    }
}

/// ApplyAttrs: the changes of `change` from `new` (the database's) set on
/// the entry (path, owner and group, mode, times), as `old` (the
/// filesystem's) had them
#[allow(clippy::too_many_arguments)]
pub fn apply_attrs(log: &LogState, fs: &FsInfo, id: &EntryId, new: &AttrSet, old: &AttrSet, change: AttrMask,
                   dry_run: bool, numbers: bool, report: &dyn Fn(&[u8])) -> i32 {
    let mask = AttrMask { std: new.mask.std & change.std, status: new.mask.status & change.status,
                          sm_info: new.mask.sm_info & change.sm_info };
    if mask.std == 0 && mask.status == 0 && mask.sm_info == 0 {
        return 0;
    }
    let mut err = 0;
    #[allow(unused_variables)]
    let path: Vec<u8> = if new.has(ATTR_INDEX_FULLPATH) {
        lamplighter_config::cstr(&new.fullpath).to_vec()
    } else {
        #[cfg(feature = "fid")]
        {
            fs.fid_path(id)
        }
        #[cfg(not(feature = "fid"))]
        {
            let _ = (fs, id);
            logs::display(log, LVL_CRIT, APPLY_TAG, b"No path: cannot apply changes to entry");
            return -libc::EINVAL;
        }
    };
    let cp = cpath(&path);
    let has = |i: u32| mask.std & (1 << i) != 0;
    if has(ATTR_INDEX_FULLPATH) {
        if !old.has(ATTR_INDEX_FULLPATH) {
            logs::display(log, LVL_CRIT, APPLY_TAG, b"Cannot rename: source path is unknown");
            err += 1;
        } else {
            let (from, to) = (lamplighter_config::cstr(&old.fullpath), lamplighter_config::cstr(&new.fullpath));
            // SAFETY: rename(2) on NUL-terminated paths
            let rc = if !dry_run && unsafe { libc::rename(cpath(from).as_ptr(), cpath(to).as_ptr()) } != 0 {
                errno()
            } else {
                0
            };
            log_change(log, report, "rename", &cat!(from, b", ", to), dry_run, rc);
        }
    }
    if has(ATTR_INDEX_UID) || has(ATTR_INDEX_GID) {
        let sub = AttrSet { mask: AttrMask::std(mask.std & ((1 << ATTR_INDEX_UID) | (1 << ATTR_INDEX_GID))),
                            ..new.clone() };
        let (u, g) = ids_of(log, &sub, numbers, false);
        if u != libc::uid_t::MAX || g != libc::gid_t::MAX {
            // SAFETY: lchown(2) on a NUL-terminated path
            let rc = if !dry_run && unsafe { libc::lchown(cp.as_ptr(), u, g) } != 0 { errno() } else { 0 };
            log_change(log, report, "lchown", &cat!(path.as_slice(), format!(", u={}, g={}", u as i32, g as i32)
                .as_bytes()), dry_run, rc);
        }
    }
    // (after chown, which can change it)
    if has(ATTR_INDEX_MODE) {
        // SAFETY: chmod(2) on a NUL-terminated path
        let rc = if !dry_run && unsafe { libc::chmod(cp.as_ptr(), new.mode as libc::mode_t) } != 0 { errno() } else { 0 };
        let mode = if new.mode == 0 { "0".to_string() } else { format!("0{:o}", new.mode) };
        log_change(log, report, "chmod", &cat!(path.as_slice(), format!(", {mode}").as_bytes()), dry_run, rc);
    }
    if mask.std & ((1 << ATTR_INDEX_LAST_ACCESS) | (1 << ATTR_INDEX_LAST_MOD) | (1 << ATTR_INDEX_LAST_MDCHANGE)) != 0 {
        let mut at: libc::time_t = -1;
        let mut mt: libc::time_t = -1;
        if has(ATTR_INDEX_LAST_ACCESS) {
            at = new.last_access as libc::time_t;
        }
        if has(ATTR_INDEX_LAST_MOD) {
            mt = new.last_mod as libc::time_t;
        }
        let mut need_stat = false;
        if at == -1 {
            if old.has(ATTR_INDEX_LAST_ACCESS) { at = old.last_access as libc::time_t } else { need_stat = true }
        }
        if mt == -1 {
            if old.has(ATTR_INDEX_LAST_MOD) { mt = old.last_mod as libc::time_t } else { need_stat = true }
        }
        if need_stat {
            // SAFETY: lstat(2) on a NUL-terminated path
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::lstat(cp.as_ptr(), &mut st) } == 0 {
                if mt == -1 {
                    mt = st.st_mtime;
                }
                if at == -1 {
                    at = st.st_atime;
                }
            }
        }
        let t = libc::utimbuf { actime: at, modtime: mt };
        // SAFETY: utime(2) on a NUL-terminated path
        let rc = if !dry_run && unsafe { libc::utime(cp.as_ptr(), &t) } != 0 { errno() } else { 0 };
        log_change(log, report, "utime", &cat!(path.as_slice(), format!(", a={at}, m={mt}").as_bytes()), dry_run, rc);
    }
    err
}

/// The entry at `path` removed, only if it is still `id` (its identity
/// read in its directory, the removal relative to it): Ok, or an errno
/// (ESTALE: another entry is there now, left alone)
pub fn remove_checked(log: &LogState, id: &EntryId, a: &AttrSet, path: &[u8], is_dir: bool) -> Result<(), i32> {
    let path = lamplighter_config::cstr(path);
    let (dir, name) = match path.iter().rposition(|&c| c == b'/') {
        Some(0) => (b"/".as_slice(), &path[1..]),
        Some(i) => (&path[..i], &path[i + 1..]),
        None => return Err(libc::EINVAL),
    };
    if name.is_empty() || name == b"." || name == b".." {
        return Err(libc::EINVAL);
    }
    let cdir = cpath(dir);
    // SAFETY: open(2) on a NUL-terminated path
    let fd = unsafe { libc::open(cdir.as_ptr(), libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(errno());
    }
    struct Close(i32);
    impl Drop for Close {
        fn drop(&mut self) {
            // SAFETY: a descriptor this function opened
            unsafe { libc::close(self.0) };
        }
    }
    let dirfd = Close(fd);
    let cname = cpath(name);
    #[cfg(feature = "fid")]
    let now = {
        let _ = a;
        let p = cat!(format!("/proc/self/fd/{}/", dirfd.0).as_bytes(), name);
        lamplighter_listmgr::lustre::path2fid(log, &p).map_err(|e| -e)?
    };
    #[cfg(not(feature = "fid"))]
    let now = {
        let _ = (a, log);
        // SAFETY: a zeroed stat filled by fstatat(2) in an open directory
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatat(dirfd.0, cname.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
            return Err(errno());
        }
        EntryId { fs_key: id.fs_key, inode: st.st_ino as u64 }
    };
    if now != *id {
        return Err(libc::ESTALE);
    }
    let flags = if is_dir { libc::AT_REMOVEDIR } else { 0 };
    // SAFETY: unlinkat(2) of a name in an open directory
    if unsafe { libc::unlinkat(dirfd.0, cname.as_ptr(), flags) } != 0 {
        return Err(errno());
    }
    Ok(())
}
