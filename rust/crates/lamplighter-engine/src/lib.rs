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

#[cfg(not(feature = "fid"))]
pub mod entryproc;
#[cfg(not(feature = "fid"))]
pub mod pipeline;
#[cfg(not(feature = "fid"))]
pub mod scan;
#[cfg(not(feature = "fid"))]
pub mod status;

/// The C code's tags
pub const ENTRYPROC_TAG: &str = "EntryProc";
pub const FSSCAN_TAG: &str = "FS_Scan";

/// time(NULL) (the side-by-side tests fix it with LL_FAKE_TIME)
pub fn now() -> i64 {
    // SAFETY: time(NULL)
    unsafe { libc::time(std::ptr::null_mut()) as i64 }
}

#[cfg(not(feature = "fid"))]
pub(crate) fn strerror(e: i32) -> String {
    // SAFETY: strerror returns a valid C string.
    unsafe { std::ffi::CStr::from_ptr(libc::strerror(e)).to_string_lossy().into_owned() }
}
