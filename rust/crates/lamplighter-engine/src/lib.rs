// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills

//! The engine's scanner and entry pipeline (stage 5b, doc/RUST-PLAN.md):
//! translated from Robinhood's src/fs_scan and src/entry_processor, and
//! proven against the C engine by scantest.py. A test-only example
//! drives it; nothing ships until the whole daemon is Rust.
//!
//! This first version runs on one thread: the walk pushes each entry
//! through the pipeline's stages as it finds it, and DB_APPLY batches
//! consecutive compatible operations, as C's worker threads do.

//!
//! POSIX builds only so far (entry ids are inodes): with `fid`, the
//! modules are left out, as GET_FID needs a Lustre filesystem.

pub mod actions;
#[cfg(feature = "changelogs")]
pub mod chglog;
#[cfg(feature = "changelogs")]
mod clpipe;
pub mod diffpipe;
pub mod entryproc;
pub mod pipeline;
pub mod policy;
pub mod restore;
pub mod undelete;
pub mod run;
pub mod scan;
pub mod status;

/// The C code's tags
pub const ENTRYPROC_TAG: &str = "EntryProc";
pub const FSSCAN_TAG: &str = "FS_Scan";

/// time(NULL) (the side-by-side tests fix it with LL_FAKE_TIME)
pub fn now() -> i64 {
    // SAFETY: time(NULL)
    unsafe { libc::time(std::ptr::null_mut()) as i64 }
}

/// rh_sleep: sleep that many seconds of time() (so it never returns when
/// time() is frozen, as under the side-by-side tests' fixed clock)
pub fn rh_sleep(seconds: i64) {
    let start = now();
    let mut remain = seconds;
    while remain > 0 {
        // SAFETY: sleep(3)
        remain = unsafe { libc::sleep(remain as u32) } as i64;
        if remain <= 0 {
            let spent = now() - start;
            if spent < seconds {
                remain = seconds - spent;
            }
        }
    }
}

pub fn strerror(e: i32) -> String {
    // SAFETY: strerror returns a valid C string.
    unsafe { std::ffi::CStr::from_ptr(libc::strerror(e)).to_string_lossy().into_owned() }
}

/// path_check_update's outcomes
#[derive(PartialEq, Eq)]
#[cfg_attr(not(feature = "fid"), allow(dead_code))]
pub(crate) enum PathCheck {
    NoChange,
    Updated,
    Orphan,
}

/// path_check_update: the parent and name from the link EA, the full path
/// by FID (the changelog pipeline, and a policy run's check of an entry)
#[cfg(feature = "fid")]
pub(crate) fn path_check_update(log: &lamplighter_config::logs::LogState, mount_point: &[u8],
                                id: &lamplighter_listmgr::fsinfo::EntryId, fid_path: &[u8],
                                a: &mut lamplighter_listmgr::attrset::AttrSet,
                                need: &lamplighter_config::attrs::AttrMask) -> PathCheck {
    use lamplighter_config::attrs::*;
    use lamplighter_config::logs::{LVL_DEBUG, LVL_MAJOR};
    use crate::pipeline::HasStd;
    let m = mask;
    let mut updated = false;
    if need.std & (m(ATTR_INDEX_NAME) | m(ATTR_INDEX_PARENT_ID)) != 0 {
        match lamplighter_listmgr::lustre::name_parent(log, fid_path, 0, 256) {
            Ok((mut parent, name)) => {
                // in a striped directory, the link EA names the stripe
                // object: the database knows the directory's master FID
                if let Ok(master) = lamplighter_listmgr::lustre::master_fid(log, mount_point, &parent) {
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
                lamplighter_config::logs::display(log, LVL_DEBUG, "PatchCheck", format!("Entry {} has no \
                    path. It is likely a volatile", id.to_str()).as_bytes());
                return PathCheck::Orphan;
            }
            Err(rc) if rc != -libc::ENOENT => {
                lamplighter_config::logs::display(log, LVL_MAJOR, "PathCheck", format!("Failed to get \
                    parent+name for {}: {}", id.to_str(), crate::strerror(-rc)).as_bytes());
            }
            Err(_) => {}
        }
    }
    if need.has_std(ATTR_INDEX_FULLPATH) {
        let (rc, path) = lamplighter_listmgr::lustre::full_path(log, mount_point, id);
        if rc == 0 {
            a.fullpath = path;
            a.mask.set_index(ATTR_INDEX_FULLPATH);
            updated = true;
        } else if rc != -libc::ENOENT {
            lamplighter_config::logs::display(log, LVL_MAJOR, "PathCheck", format!("Failed to retrieve \
                fullpath for {}: {}", id.to_str(), crate::strerror(-rc)).as_bytes());
        }
    }
    if updated { PathCheck::Updated } else { PathCheck::NoChange }
}
