// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/common/lustre_tools.c (Lustre_Init,
// Lustre_GetFidFromPath, Lustre_GetFullPath) and src/common/rbh_logs.c
// (rbh_adjust_log_level_external) (Copyright (C) CEA/DAM, CeCILL-C).

//! The calls to liblustreapi (Lustre builds), through its C interface as
//! the C code makes them: its messages routed to the tools' logs, FIDs
//! from paths and paths from FIDs.

use std::ffi::{CStr, CString};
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
    fn llapi_fd2fid(fd: c_int, fid: *mut EntryId) -> c_int;
    fn llapi_file_get_stripe(path: *const c_char, lum: *mut c_void) -> c_int;
    fn llapi_file_create(name: *const c_char, stripe_size: std::os::raw::c_ulonglong, stripe_offset: c_int,
                         stripe_count: c_int, stripe_pattern: c_int) -> c_int;
    fn llapi_file_create_pool(name: *const c_char, stripe_size: std::os::raw::c_ulonglong, stripe_offset: c_int,
                              stripe_count: c_int, stripe_pattern: c_int, pool_name: *const c_char) -> c_int;
    fn llapi_obd_statfs(path: *mut c_char, typ: u32, index: u32, stat_buf: *mut c_void, uuid_buf: *mut c_void)
        -> c_int;
    fn llapi_get_poolmembers(poolname: *const c_char, members: *mut *mut c_char, list_size: c_int,
                             buffer: *mut c_char, buffer_size: c_int) -> c_int;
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

/// Lustre_GetFidByFd
#[cfg(feature = "fid")]
pub fn fd2fid(log: &LogState, fd: c_int) -> Result<EntryId, i32> {
    let mut id = EntryId::default();
    // SAFETY: an open descriptor and a struct lu_fid.
    let rc = unsafe { llapi_fd2fid(fd, &mut id) };
    if rc != 0 && rc != -libc::ENOENT && rc != -libc::ESTALE {
        logs::display(log, LVL_DEBUG, "Fd2Fid", format!("llapi_fd2fid()={rc}").as_bytes());
    }
    if rc != 0 { Err(rc) } else { Ok(id) }
}

// --- stripes ---------------------------------------------------------------
//
// The layouts liblustreapi returns (struct lov_user_md_v1, _v3,
// lov_comp_md_v1 and their entries), read at the offsets of Lustre's
// headers. rust/difftest/c/lumoffs.c prints those offsets from the
// headers a build uses, and the side-by-side tests check them against
// these constants.

/// LOV_USER_MAGIC_V1, _V3, _COMP_V1
pub const LOV_USER_MAGIC_V1: u32 = 0x0bd1_0bd0;
pub const LOV_USER_MAGIC_V3: u32 = 0x0bd3_0bd0;
pub const LOV_USER_MAGIC_COMP_V1: u32 = 0x0bd6_0bd0;
pub const LOV_PATTERN_F_RELEASED: u32 = 0x8000_0000;
pub const LCME_FL_INIT: u32 = 0x10;
/// LOV_MAXPOOLNAME
pub const LOV_MAXPOOLNAME: usize = 15;
/// LUM_SIZE_MAX: sizeof(struct lov_user_md_v3) + LOV_MAX_STRIPE_COUNT objects
pub const LUM_SIZE_MAX: usize = 48 + 2000 * 24;
/// IOC_MDC_GETFILESTRIPE: _IOWR('i', 21, struct lov_user_md *)
pub const IOC_MDC_GETFILESTRIPE: u64 = 0xc008_6915;

/// Offsets in the layouts: (lov_user_md: magic, pattern, stripe_size,
/// stripe_count, layout_gen, objects; v3: pool_name, objects; an object:
/// size, oi_id, oi_seq, ost_gen, ost_idx; lov_comp_md_v1: layout_gen,
/// entry_count, entries; an entry: size, flags, offset)
pub mod off {
    pub const LMM_MAGIC: usize = 0;
    pub const LMM_PATTERN: usize = 4;
    pub const LMM_STRIPE_SIZE: usize = 24;
    pub const LMM_STRIPE_COUNT: usize = 28;
    pub const LMM_LAYOUT_GEN: usize = 30;
    pub const LMM_OBJECTS_V1: usize = 32;
    pub const LMM_POOL_NAME: usize = 32;
    pub const LMM_OBJECTS_V3: usize = 48;
    pub const OBJ_SIZE: usize = 24;
    pub const OBJ_OI_ID: usize = 0;
    pub const OBJ_OI_SEQ: usize = 8;
    pub const OBJ_OST_GEN: usize = 16;
    pub const OBJ_OST_IDX: usize = 20;
    pub const LCM_LAYOUT_GEN: usize = 8;
    pub const LCM_ENTRY_COUNT: usize = 14;
    pub const LCM_ENTRIES: usize = 32;
    pub const LCME_SIZE: usize = 48;
    pub const LCME_FLAGS: usize = 4;
    pub const LCME_OFFSET: usize = 24;
}

/// TAG_STRIPE
const TAG_STRIPE: &str = "GetStripe";

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(b.get(o..o + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(b.get(o..o + 4)?.try_into().ok()?))
}
fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_ne_bytes(b.get(o..o + 8)?.try_into().ok()?))
}

/// set_empty_stripe
pub fn empty_stripe() -> (crate::attrset::StripeInfo, Vec<crate::attrset::StripeItem>) {
    // (VALID_NOSTRIPE: HAVE_LLAPI_FSWAP_LAYOUTS, every Lustre since 2.4)
    (crate::attrset::StripeInfo { validator: -1, ..Default::default() }, Vec::new())
}

/// objects2stripe_items
fn objects(lum: &[u8], at: usize, count: usize) -> Option<Vec<crate::attrset::StripeItem>> {
    (0..count).map(|i| {
        let o = at + i * off::OBJ_SIZE;
        Some(crate::attrset::StripeItem {
            obj_id: u64_at(lum, o + off::OBJ_OI_ID)?,
            obj_seq: u64_at(lum, o + off::OBJ_OI_SEQ)?,
            ost_gen: u32_at(lum, o + off::OBJ_OST_GEN)?,
            ost_idx: u32_at(lum, o + off::OBJ_OST_IDX)?,
        })
    }).collect()
}

/// fill_stripe_info: the stripe information of a layout (v1, v3, or for a
/// composite layout the last initialised component's), or -errno
pub fn fill_stripe_info(log: &LogState, lum: &[u8])
    -> Result<(crate::attrset::StripeInfo, Vec<crate::attrset::StripeItem>), i32> {
    use crate::attrset::StripeInfo;
    let short = || -libc::EINVAL;
    let magic = u32_at(lum, off::LMM_MAGIC).ok_or_else(short)?;
    match magic {
        LOV_USER_MAGIC_V1 | LOV_USER_MAGIC_V3 => {
            let pattern = u32_at(lum, off::LMM_PATTERN).ok_or_else(short)?;
            let count = u16_at(lum, off::LMM_STRIPE_COUNT).ok_or_else(short)? as u32;
            let released = pattern & LOV_PATTERN_F_RELEASED != 0;
            let v3 = magic == LOV_USER_MAGIC_V3;
            let pool_name = if v3 {
                let p = lum.get(off::LMM_POOL_NAME..off::LMM_POOL_NAME + LOV_MAXPOOLNAME).ok_or_else(short)?;
                lamplighter_config::cstr(p).to_vec()
            } else {
                Vec::new()
            };
            let info = StripeInfo {
                stripe_size: u32_at(lum, off::LMM_STRIPE_SIZE).ok_or_else(short)?,
                // (v1: no stripe for released layouts; v3 keeps the count,
                // as C does)
                stripe_count: if released && !v3 { 0 } else { count },
                pool_name,
                validator: u16_at(lum, off::LMM_LAYOUT_GEN).ok_or_else(short)? as i32,
            };
            let items = if count == 0 || released {
                Vec::new()
            } else {
                let at = if v3 { off::LMM_OBJECTS_V3 } else { off::LMM_OBJECTS_V1 };
                objects(lum, at, count as usize).ok_or_else(short)?
            };
            Ok((info, items))
        }
        LOV_USER_MAGIC_COMP_V1 => {
            // FIXME in C: only the last initialised component is kept (a
            // better support of PFL needs a schema change)
            let n = u16_at(lum, off::LCM_ENTRY_COUNT).ok_or_else(short)? as usize;
            // no component: no stripe. (C set an empty stripe, then read
            // component 0 anyway, whose offset in an empty layout is the
            // composite layout itself, and recursed until the stack ran out.)
            if n == 0 {
                return Ok(empty_stripe());
            }
            let mut last = 0;
            for i in 1..n {
                let flags = u32_at(lum, off::LCM_ENTRIES + i * off::LCME_SIZE + off::LCME_FLAGS).ok_or_else(short)?;
                if flags & LCME_FL_INIT != 0 {
                    last = i;
                }
            }
            let o = u32_at(lum, off::LCM_ENTRIES + last * off::LCME_SIZE + off::LCME_OFFSET).ok_or_else(short)?;
            let sub = lum.get(o as usize..).ok_or_else(short)?;
            // (a component is a plain layout: never a composite one, which
            // would recurse)
            if u32_at(sub, off::LMM_MAGIC) == Some(LOV_USER_MAGIC_COMP_V1) {
                return Err(-libc::EINVAL);
            }
            let (mut info, items) = fill_stripe_info(log, sub)?;
            // the composite layout's generation, not the component's
            info.validator = u32_at(lum, off::LCM_LAYOUT_GEN).ok_or_else(short)? as i32;
            Ok((info, items))
        }
        _ => {
            logs::display(log, LVL_CRIT, TAG_STRIPE,
                // (%#X: "0X" and upper case, "0" alone for zero)
                if magic == 0 { "Unsupported Luster magic number from getstripe: 0".to_string() } else {
                    format!("Unsupported Luster magic number from getstripe: 0X{magic:X}")
                }.as_bytes());
            Err(-libc::EINVAL)
        }
    }
}

/// File_GetStripeByDirFd: the stripes of `name` in the directory `dirfd`
/// (an empty layout when it has none), or -errno (logged as C does)
pub fn stripe_by_dirfd(log: &LogState, dirfd: c_int, name: &[u8])
    -> Result<(crate::attrset::StripeInfo, Vec<crate::attrset::StripeItem>), i32> {
    if name.is_empty() {
        return Err(-libc::EFAULT);
    }
    let mut lum = vec![0u8; LUM_SIZE_MAX];
    let n = name.len().min(LUM_SIZE_MAX - 1);
    lum[..n].copy_from_slice(&name[..n]);
    // SAFETY: an open directory and a LUM_SIZE_MAX buffer, as C passes it.
    let rc = unsafe { libc::ioctl(dirfd, IOC_MDC_GETFILESTRIPE as _, lum.as_mut_ptr()) };
    if rc == 0 {
        return fill_stripe_info(log, &lum);
    }
    let rc = -std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    if rc == -libc::ENODATA {
        logs::display(log, LVL_DEBUG, TAG_STRIPE, &cat!(b"File ", name, b" has no stripe information"));
        return Ok(empty_stripe());
    }
    if rc != -libc::ENOENT && rc != -libc::ESTALE {
        logs::display(log, LVL_CRIT, TAG_STRIPE, &cat!(format!("Error {rc} getting stripe info for ").as_bytes(), name));
    }
    Err(rc)
}

/// File_GetStripeByPath: the stripes of a path (an empty layout when it
/// has none), or -errno (logged as C does)
pub fn stripe_by_path(log: &LogState, path: &[u8])
    -> Result<(crate::attrset::StripeInfo, Vec<crate::attrset::StripeItem>), i32> {
    if path.is_empty() {
        return Err(-libc::EFAULT);
    }
    let c = CString::new(lamplighter_config::cstr(path)).map_err(|_| -libc::EINVAL)?;
    let mut lum = vec![0u8; LUM_SIZE_MAX];
    // SAFETY: a C string and a LUM_SIZE_MAX buffer, as C passes them.
    let rc = unsafe { llapi_file_get_stripe(c.as_ptr(), lum.as_mut_ptr() as *mut c_void) };
    if rc == 0 {
        return fill_stripe_info(log, &lum);
    }
    if rc == -libc::ENODATA {
        logs::display(log, LVL_DEBUG, TAG_STRIPE, &cat!(b"File ", path, b" has no stripe information"));
        return Ok(empty_stripe());
    }
    if rc != -libc::ENOENT && rc != -libc::ESTALE {
        logs::display(log, LVL_CRIT, TAG_STRIPE, &cat!(format!("Error {rc} getting stripe info for ").as_bytes(), path));
    }
    Err(rc)
}

/// Lustre_GetNameParent: the parent FID and name of link `linkno` in the
/// link EA of `path`; -ENODATA beyond the last link. (C read the header
/// and entries without checking they were in what lgetxattr returned:
/// they are checked, -EPROTO.)
#[cfg(feature = "fid")]
pub fn name_parent(log: &LogState, path: &[u8], linkno: u32, namelen: usize) -> Result<(EntryId, Vec<u8>), i32> {
    const HEADER: usize = 24;
    const ENTRY: usize = 18;
    let c = CString::new(lamplighter_config::cstr(path)).map_err(|_| -libc::EINVAL)?;
    let mut buf = vec![0u8; 4096];
    // SAFETY: a C string, our buffer
    let n = unsafe { libc::lgetxattr(c.as_ptr(), c"trusted.link".as_ptr(), buf.as_mut_ptr() as *mut c_void, buf.len()) };
    if n < 0 {
        return Err(-std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
    }
    let buf = &buf[..n as usize];
    let reccount = u32_at(buf, 4).ok_or(-libc::EPROTO)?;
    if linkno >= reccount {
        return Err(-libc::ENODATA);
    }
    let mut at = HEADER;
    let reclen = |at: usize| -> Result<usize, i32> {
        let b = buf.get(at..at + 2).ok_or(-libc::EPROTO)?;
        Ok(((b[0] as usize) << 8) | b[1] as usize)
    };
    for _ in 0..linkno {
        at += reclen(at)?;
    }
    let len = reclen(at)?;
    let e = buf.get(at..at + len.max(ENTRY)).ok_or(-libc::EPROTO)?;
    let be = |o: usize, n: usize| e[o..o + n].iter().fold(0u64, |v, &b| (v << 8) | b as u64);
    let pfid = EntryId { seq: be(2, 8), oid: be(10, 4) as u32, ver: be(14, 4) as u32 };
    if !(pfid.seq >= 0x2_0000_0000 && pfid.ver == 0 || (12..=0xffff_ffff).contains(&pfid.seq)
        || (0x1_0000_0000..=0x1_ffff_ffff).contains(&pfid.seq) || (pfid.seq > 0 && pfid.seq <= 11)) {
        logs::display(log, LVL_MAJOR, "Lustre_GetNameParent", format!("insane fid: {}", pfid.to_str()).as_bytes());
        return Err(-libc::EPROTO);
    }
    let len = len.saturating_sub(ENTRY);
    if len >= namelen {
        return Err(-libc::ERANGE);
    }
    // (strncpy: up to a NUL)
    Ok((pfid, lamplighter_config::cstr(&e[ENTRY..ENTRY + len]).to_vec()))
}

/// Lustre_GetMasterFid: the FID by which a striped directory is known
/// (its path's), for a FID that may be one of its stripes; cached
#[cfg(feature = "fid")]
pub fn master_fid(log: &LogState, mount_point: &[u8], fid: &EntryId) -> Result<EntryId, i32> {
    use std::collections::HashMap;
    use std::sync::Mutex;
    const MASTER_FID_CACHE_MAX: usize = 65536;
    static CACHE: Mutex<Option<HashMap<EntryId, EntryId>>> = Mutex::new(None);
    if let Some(m) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).get(fid) {
        return Ok(*m);
    }
    let (rc, path) = full_path(log, mount_point, fid);
    if rc != 0 {
        return Err(rc);
    }
    let master = path2fid(log, &path)?;
    let mut g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let c = g.get_or_insert_with(HashMap::new);
    if c.len() >= MASTER_FID_CACHE_MAX {
        c.clear();
    }
    c.insert(*fid, master);
    Ok(master)
}

// --- OST and pool usage (the usage triggers, stage 6b) ---------------------------

/// A filesystem's, an OST's or a pool's usage (the fields of struct
/// statfs the usage triggers read)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub bsize: u64,
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
    pub files: u64,
    pub ffree: u64,
}

/// LL_STATFS_LOV
const LL_STATFS_LOV: u32 = 2;

const TAG_OSTDF: &str = "OST_df";
const TAG_POOLDF: &str = "pool_df";

/// Get_OST_usage ('ost df'): Err(ENODEV) past the last OST index
pub fn ost_usage(log: &LogState, fs_path: &[u8], ost_index: u32) -> Result<Usage, i32> {
    let p = CString::new(lamplighter_config::cstr(fs_path)).map_err(|_| libc::EINVAL)?;
    // struct obd_statfs (152 bytes) and struct obd_uuid (40 bytes), with room
    let mut st = [0u64; 32];
    let mut uuid = [0u8; 64];
    // SAFETY: llapi_obd_statfs does not modify the path (checked in its
    // code); the buffers are larger than the structures.
    let rc = unsafe {
        llapi_obd_statfs(p.as_ptr() as *mut c_char, LL_STATFS_LOV, ost_index, st.as_mut_ptr() as *mut c_void,
                         uuid.as_mut_ptr() as *mut c_void)
    };
    if rc == -libc::ENODEV {
        // end of list
        return Err(-rc);
    } else if rc == -libc::EAGAIN {
        // gap in OST indexes?
        logs::display(log, LVL_EVENT, TAG_OSTDF, &cat!(format!("OST #{ost_index} does not exist in filesystem ")
            .as_bytes(), fs_path));
        return Err(-rc);
    } else if rc != 0 {
        logs::display(log, LVL_CRIT, TAG_OSTDF, format!("Error {} in llapi_obd_statfs(). Cannot retrieve info about \
            OST #{ost_index}", -rc).as_bytes());
        return Err(-rc);
    }
    // os_type, os_blocks, os_bfree, os_bavail, os_files, os_ffree, then
    // os_fsid[40], then the __u32 os_bsize (at byte 88)
    let bsize = (st[11] & 0xffff_ffff) as u32;
    let bsize = if cfg!(target_endian = "little") { bsize } else { (st[11] >> 32) as u32 };
    Ok(Usage { bsize: bsize as u64, blocks: st[1], bfree: st[2], bavail: st[3], files: st[4], ffree: st[5] })
}

/// Get_pool_usage: the sum of the usage of a pool's OSTs
pub fn pool_usage(log: &LogState, fsname: &[u8], mount_point: &[u8], poolname: &[u8]) -> Result<Usage, i32> {
    let pool = CString::new(cat!(fsname, b".", lamplighter_config::cstr(poolname))).map_err(|_| libc::EINVAL)?;
    let mut count: usize = 256;
    let members = loop {
        // obd_uuid entries (40 bytes) and the pointers to them
        let mut buffer = vec![0 as c_char; 40 * count];
        let mut list: Vec<*mut c_char> = vec![std::ptr::null_mut(); count];
        // SAFETY: valid buffers of the sizes given.
        let rc = unsafe {
            llapi_get_poolmembers(pool.as_ptr(), list.as_mut_ptr(), count as c_int, buffer.as_mut_ptr(),
                                  buffer.len() as c_int)
        };
        if rc == -libc::EOVERFLOW {
            // buffer too small: twice as large
            count *= 2;
            continue;
        }
        if rc < 0 {
            return Err(-rc);
        }
        // SAFETY: the first rc pointers point to NUL-terminated names in buffer.
        break list[..rc as usize].iter().map(|&m| unsafe { CStr::from_ptr(m) }.to_bytes().to_vec())
            .collect::<Vec<_>>();
    };
    let mut sum = Usage::default();
    for m in members {
        // the OST index in <fsname>-OST<index>_UUID
        let Some(dash) = m.iter().rposition(|&c| c == b'-') else {
            logs::display(log, LVL_CRIT, TAG_POOLDF, &cat!(b"Invalid OST format: '", m, b"'"));
            return Err(libc::EINVAL);
        };
        let ost = &m[dash + 1..];
        let index = ost.strip_prefix(b"OST").and_then(|h| {
            let n = h.iter().take_while(|c| c.is_ascii_hexdigit()).count();
            (n > 0).then(|| u32::from_str_radix(std::str::from_utf8(&h[..n]).unwrap_or("0"), 16).ok()).flatten()
        });
        let Some(index) = index else {
            logs::display(log, LVL_CRIT, TAG_POOLDF, &cat!(b"Could not find OST index in string '", ost, b"'"));
            return Err(libc::EINVAL);
        };
        let u = ost_usage(log, mount_point, index)?;
        sum.blocks += u.blocks;
        sum.bfree += u.bfree;
        sum.bavail += u.bavail;
        sum.bsize = u.bsize;
        sum.ffree += u.ffree;
        sum.files += u.files;
    }
    Ok(sum)
}

/// CreateStriped: the file created with the stripes it had (its pool, its
/// size and count); 0, -EEXIST, or an error. `overwrite`: an entry at the
/// path is removed first.
pub fn create_striped(log: &LogState, path: &[u8], old: &crate::attrset::StripeInfo, overwrite: bool) -> i32 {
    let p = std::ffi::CString::new(lamplighter_config::cstr(path)).unwrap_or_default();
    let pool = lamplighter_config::cstr(&old.pool_name);
    // SAFETY: NUL-terminated strings
    let rc = unsafe {
        if pool.is_empty() {
            llapi_file_create(p.as_ptr(), old.stripe_size as u64, -1, old.stripe_count as c_int, 0)
        } else {
            let cp = std::ffi::CString::new(pool).unwrap_or_default();
            llapi_file_create_pool(p.as_ptr(), old.stripe_size as u64, -1, old.stripe_count as c_int, 0, cp.as_ptr())
        }
    };
    if rc == -libc::EEXIST && overwrite {
        // SAFETY: unlink(2) on a NUL-terminated path
        if unsafe { libc::unlink(p.as_ptr()) } != 0 {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            lamplighter_config::logs::display(log, LVL_MAJOR, "CreateStriped", &lamplighter_config::cat!(
                b"Can't remove previous entry ", path, format!(": {}", std::io::Error::from_raw_os_error(e).to_string().split(" (os error").next().unwrap_or("")).as_bytes()));
            return -e;
        }
        return create_striped(log, path, old, false);
    } else if rc != 0 && rc != -libc::EEXIST {
        lamplighter_config::logs::display(log, LVL_MAJOR, "CreateStriped", &lamplighter_config::cat!(
            format!("Error {rc} creating '").as_bytes(), path, b"' with stripe."));
    }
    rc
}
