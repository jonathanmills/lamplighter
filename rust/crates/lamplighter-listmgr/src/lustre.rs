// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/common/lustre_tools.c (Lustre_Init,
// Lustre_GetFidFromPath, Lustre_GetFullPath) and src/common/rbh_logs.c
// (rbh_adjust_log_level_external) (Copyright (C) CEA/DAM, CeCILL-C).

//! The calls to liblustreapi (Lustre builds), through its C interface as
//! the C code makes them: its messages routed to the tools' logs, FIDs
//! from paths and paths from FIDs.

use std::ffi::CString;
use std::os::raw::{c_char, c_int, c_void};
use std::sync::Mutex;

use lamplighter_config::cat;
use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_DEBUG, LVL_EVENT, LVL_MAJOR, LVL_VERB};

use crate::fsinfo::EntryId;

/// enum llapi_message_level
const LLAPI_MSG_FATAL: c_int = 1;
const LLAPI_MSG_ERROR: c_int = 2;
const LLAPI_MSG_WARN: c_int = 3;
const LLAPI_MSG_NORMAL: c_int = 4;
const LLAPI_MSG_INFO: c_int = 5;
const LLAPI_MSG_DEBUG: c_int = 6;
const LLAPI_MSG_MASK: c_int = 7;

/// llapi_log_callback_t. Its last parameter is a va_list, which reaches
/// the callback as a pointer on x86_64 (an array type) and on aarch64 (a
/// 32-byte structure, passed by reference); it is only handed on to
/// vsnprintf.
type LogCallback = unsafe extern "C" fn(level: c_int, err: c_int, fmt: *const c_char, ap: *mut c_void);

#[link(name = "lustreapi")]
extern "C" {
    fn llapi_msg_set_level(level: c_int);
    fn llapi_error_callback_set(cb: Option<LogCallback>) -> Option<LogCallback>;
    fn llapi_info_callback_set(cb: Option<LogCallback>) -> Option<LogCallback>;
    #[cfg(feature = "fid")]
    fn llapi_path2fid(path: *const c_char, fid: *mut EntryId) -> c_int;
    #[cfg(feature = "fid")]
    fn llapi_fid2path(device: *const c_char, fidstr: *const c_char, path: *mut c_char, pathlen: c_int,
                      recno: *mut i64, linkno: *mut c_int) -> c_int;
}

extern "C" {
    fn vsnprintf(buf: *mut c_char, n: usize, fmt: *const c_char, ap: *mut c_void) -> c_int;
}

/// The log settings liblustreapi's messages go to.
static LOG: Mutex<Option<LogState>> = Mutex::new(None);

/// lustre_msg_level_convert
fn from_llapi(level: c_int) -> i32 {
    match level & LLAPI_MSG_MASK {
        LLAPI_MSG_FATAL | LLAPI_MSG_ERROR => LVL_CRIT,
        LLAPI_MSG_WARN => LVL_MAJOR,
        LLAPI_MSG_NORMAL | LLAPI_MSG_INFO => LVL_VERB,
        _ => LVL_DEBUG,
    }
}

/// rbh_msg_level_convert
fn to_llapi(level: i32) -> c_int {
    match level {
        LVL_CRIT => LLAPI_MSG_ERROR,
        LVL_MAJOR => LLAPI_MSG_WARN,
        LVL_EVENT => LLAPI_MSG_NORMAL,
        LVL_VERB => LLAPI_MSG_INFO,
        _ => LLAPI_MSG_DEBUG,
    }
}

/// display_llapi_msg
unsafe extern "C" fn display_llapi_msg(level: c_int, _err: c_int, fmt: *const c_char, ap: *mut c_void) {
    let mut buf = [0u8; 4096];
    // SAFETY: fmt and ap are liblustreapi's message; buf bounds the output.
    let n = unsafe { vsnprintf(buf.as_mut_ptr() as *mut c_char, buf.len(), fmt, ap) };
    let n = (n.max(0) as usize).min(buf.len() - 1);
    if let Ok(guard) = LOG.lock() {
        if let Some(log) = guard.as_ref() {
            logs::display(log, from_llapi(level), "llapi", &buf[..n]);
        }
    }
}

/// Lustre_Init: liblustreapi's messages at the tool's log level, in its logs
pub fn init(log: &LogState) {
    if let Ok(mut g) = LOG.lock() {
        *g = Some(log.clone());
    }
    // SAFETY: plain liblustreapi settings; the callback lives forever.
    unsafe {
        llapi_msg_set_level(to_llapi(log.debug_level()));
        llapi_error_callback_set(Some(display_llapi_msg));
        llapi_info_callback_set(Some(display_llapi_msg));
    }
}

/// Lustre_GetFidFromPath
#[cfg(feature = "fid")]
pub fn path2fid(log: &LogState, path: &[u8]) -> Result<EntryId, i32> {
    let c = CString::new(lamplighter_config::cstr(path)).map_err(|_| -libc::EINVAL)?;
    let mut id = EntryId::default();
    // SAFETY: a C string and a struct lu_fid.
    let rc = unsafe { llapi_path2fid(c.as_ptr(), &mut id) };
    if rc != 0 && rc != -libc::ENOENT && rc != -libc::ESTALE {
        logs::display(log, LVL_DEBUG, "Path2Fid", &cat!(b"llapi_path2fid(", path,
            format!(")={rc}, seq={:x}, oid={:x}, ver={:x}", id.seq, id.oid, id.ver)));
    }
    if rc != 0 { Err(rc) } else { Ok(id) }
}

/// Lustre_GetFullPath: the path of a FID (with a result code; the path is
/// the mount point alone when fid2path fails)
#[cfg(feature = "fid")]
pub fn full_path(log: &LogState, mount_point: &[u8], id: &EntryId) -> (i32, Vec<u8>) {
    /// sizeof(path) in the callers: RBH_PATH_MAX
    const LEN: usize = 4096;
    let mut full = cat!(mount_point, b"/");
    let fid = id.to_str();
    let mut buf = vec![0u8; LEN];
    let (mut recno, mut linkno): (i64, c_int) = (-1, 0);
    let mp = CString::new(lamplighter_config::cstr(mount_point)).unwrap_or_default();
    let fc = CString::new(fid.clone()).expect("no NUL");
    let room = LEN as i64 - mount_point.len() as i64 - 2;
    // SAFETY: C strings; buf holds `room` bytes and more.
    let rc = unsafe {
        llapi_fid2path(mp.as_ptr(), fc.as_ptr(), buf.as_mut_ptr() as *mut c_char, room as c_int, &mut recno, &mut linkno)
    };
    full.extend_from_slice(lamplighter_config::cstr(&buf));
    if rc != 0 && rc != -libc::ENOENT && rc != -libc::ESTALE {
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        logs::display(log, LVL_CRIT, "Fid2Path", &cat!(format!("Error {rc} calling llapi_fid2path("), mount_point,
            format!(",{fid},{recno},{linkno}), errno={errno}. Cannot retrieve full path for {fid}")));
    } else {
        while full.len() > 1 && full.last() == Some(&b'/') {
            full.pop();
        }
    }
    // clean double slashes
    let mut out = Vec::with_capacity(full.len());
    for &c in &full {
        if !(c == b'/' && out.last() == Some(&b'/')) {
            out.push(c);
        }
    }
    (rc, out)
}

/// struct fsxattr
#[repr(C)]
#[derive(Default)]
struct FsXattr {
    xflags: u32,
    extsize: u32,
    nextents: u32,
    projid: u32,
    cowextsize: u32,
    pad: [u8; 8],
}

/// FS_IOC_FSGETXATTR: _IOR('X', 31, struct fsxattr)
const FS_IOC_FSGETXATTR: libc::c_ulong = 0x801C_581F;

/// lustre_project_get_id: the project id of a path, or -errno
pub fn project_get_id(log: &LogState, path: &[u8]) -> i32 {
    let Ok(c) = CString::new(lamplighter_config::cstr(path)) else { return -libc::EINVAL };
    let strerror = |e: i32| {
        // SAFETY: strerror returns a valid C string.
        unsafe { std::ffi::CStr::from_ptr(libc::strerror(e)) }.to_bytes().to_vec()
    };
    // SAFETY: open/ioctl/close on our own descriptor and struct.
    unsafe {
        let fd = libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_NOCTTY | libc::O_NDELAY);
        if fd < 0 {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            logs::display(log, LVL_CRIT, "projid", &cat!(b"Error: project_get_xattr: failed to open '", path, b"': ",
                strerror(e)));
            return -e;
        }
        let mut fsx = FsXattr::default();
        let rc = if libc::ioctl(fd, FS_IOC_FSGETXATTR as _, &mut fsx as *mut FsXattr) != 0 {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            logs::display(log, LVL_CRIT, "projid", &cat!(b"Error: project_get_xattr: failed to get xattr for '", path,
                b"': ", strerror(e)));
            -e
        } else {
            fsx.projid as i32
        };
        libc::close(fd);
        rc
    }
}
