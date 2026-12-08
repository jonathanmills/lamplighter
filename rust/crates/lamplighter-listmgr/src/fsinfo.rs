// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/common/rbh_misc.c (InitFS,
// check_fs_info, set_fs_info, path2id) (Copyright (C) CEA/DAM, CeCILL-C).

//! The filesystem a configuration manages: its mount point (from the
//! mount table), its key (fs_key: a hash of its name, its fsid or its
//! device), and the id of its root directory. Entry ids are
//! (fs_key, inode) in POSIX builds.

use std::ffi::{CStr, CString};

use lamplighter_config::cat;
use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_DEBUG, LVL_EVENT, LVL_MAJOR};
use lamplighter_config::modules::{GlobalConfig, FSKEY_DEVID, FSKEY_FSID, FSKEY_FSNAME};

/// entry_id_t (POSIX builds: the filesystem key and the inode number)
#[cfg(not(feature = "fid"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct EntryId {
    pub fs_key: u64,
    pub inode: u64,
}

/// entry_id_t (builds that address entries by FID: struct lu_fid)
#[cfg(feature = "fid")]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct EntryId {
    pub seq: u64,
    pub oid: u32,
    pub ver: u32,
}

/// printf's "%#llx": "0x" and the hexadecimal digits, but "0" for zero
#[cfg(feature = "fid")]
fn alt_hex(v: u64) -> String {
    if v == 0 { "0".to_string() } else { format!("{v:#x}") }
}

impl EntryId {
    /// DFID: "%"PRIX64"/%lu" (POSIX), "[%#llx:0x%x:0x%x]" (FID)
    pub fn to_str(&self) -> String {
        #[cfg(not(feature = "fid"))]
        return format!("{:X}/{}", self.fs_key, self.inode);
        #[cfg(feature = "fid")]
        return format!("[{}]", self.nobrace());
    }

    /// DFID_NOBRACE: as DFID (POSIX), "%#llx:0x%x:0x%x" (FID)
    pub fn nobrace(&self) -> String {
        #[cfg(not(feature = "fid"))]
        return self.to_str();
        #[cfg(feature = "fid")]
        return format!("{}:0x{:x}:0x{:x}", alt_hex(self.seq), self.oid, self.ver);
    }
}

impl EntryId {
    /// sscanf(s, SFID, RFID(id)) == FID_SCAN_CNT: "0X<hex>/<dec>" (POSIX),
    /// "0x<hex>:0x<hex>:0x<hex>" (FID)
    pub fn scan_sfid(s: &[u8]) -> Option<EntryId> {
        let c = CString::new(lamplighter_config::cstr(s)).ok()?;
        #[cfg(not(feature = "fid"))]
        {
            let (mut k, mut i): (u64, u64) = (0, 0);
            // SAFETY: the format matches the two arguments.
            let n = unsafe {
                libc::sscanf(c.as_ptr(), b"0X%lX/%lu\0".as_ptr() as *const libc::c_char, &mut k as *mut u64,
                             &mut i as *mut u64)
            };
            (n == 2).then_some(EntryId { fs_key: k, inode: i })
        }
        #[cfg(feature = "fid")]
        {
            let mut id = EntryId::default();
            // SAFETY: the format matches the three arguments.
            let n = unsafe {
                libc::sscanf(c.as_ptr(), b"0x%llx:0x%x:0x%x\0".as_ptr() as *const libc::c_char, &mut id.seq as *mut u64,
                             &mut id.oid as *mut u32, &mut id.ver as *mut u32)
            };
            (n == 3).then_some(id)
        }
    }
}

impl EntryId {
    /// sscanf(s, SFID, RFID(id)) > 0: as many fields as match (the others 0)
    pub fn scan_sfid_partial(s: &[u8]) -> Option<EntryId> {
        let c = CString::new(lamplighter_config::cstr(s)).ok()?;
        #[cfg(not(feature = "fid"))]
        {
            let (mut k, mut i): (u64, u64) = (0, 0);
            // SAFETY: the format matches the two arguments.
            let n = unsafe {
                libc::sscanf(c.as_ptr(), b"0X%lX/%lu\0".as_ptr() as *const libc::c_char, &mut k as *mut u64,
                             &mut i as *mut u64)
            };
            (n > 0).then_some(EntryId { fs_key: k, inode: i })
        }
        #[cfg(feature = "fid")]
        {
            let mut id = EntryId::default();
            // SAFETY: the format matches the three arguments.
            let n = unsafe {
                libc::sscanf(c.as_ptr(), b"0x%llx:0x%x:0x%x\0".as_ptr() as *const libc::c_char, &mut id.seq as *mut u64,
                             &mut id.oid as *mut u32, &mut id.ver as *mut u32)
            };
            (n > 0).then_some(id)
        }
    }
}

/// The filesystem identity InitFS sets (the C code's globals).
#[derive(Clone, Debug, Default)]
pub struct FsInfo {
    pub mount_point: Vec<u8>,
    pub fsname: Vec<u8>,
    pub dev_id: u64,
    /// 0 until initialised
    pub fs_key: u64,
    pub root_id: EntryId,
    /// the FIDs of <mount>/.lustre and <mount>/.lustre/fid (FID builds)
    pub dot_lustre_fid: EntryId,
    pub fid_fid: EntryId,
}

pub(crate) fn strerror(e: i32) -> String {
    // SAFETY: strerror returns a valid C string.
    unsafe { CStr::from_ptr(libc::strerror(e)).to_string_lossy().into_owned() }
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn cs(s: &[u8]) -> CString {
    CString::new(lamplighter_config::cstr(s)).expect("no NUL")
}

const LAST_32PRIME: u64 = 0xFFFF_FFFB;

/// hash_name (each char is a signed C char, converted to unsigned int)
fn hash_name(s: &[u8]) -> u64 {
    let mut val: u64 = 1;
    for &c in s {
        let v = (c as i8) as i32 as u32 as u64;
        val = (val << 5).wrapping_sub(val).wrapping_add(v);
    }
    val % LAST_32PRIME
}

/// fsidto64: fsid_t is 8 bytes on Linux: its two ints, as one u64
fn fsidto64(log: &LogState, fsid: libc::fsid_t) -> u64 {
    // SAFETY: fsid_t is two c_ints (8 bytes).
    let out = unsafe { std::mem::transmute::<libc::fsid_t, u64>(fsid) };
    logs::display(log, LVL_DEBUG, "fsidto64", format!("sizeof(fsid)=8 <= 64bits, fsid as 64={out:X}").as_bytes());
    out
}

/// lstat
fn lstat(path: &[u8]) -> Result<libc::stat, i32> {
    let p = cs(path);
    // SAFETY: valid path and output buffer.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::lstat(p.as_ptr(), &mut st) != 0 {
            return Err(-errno());
        }
        Ok(st)
    }
}

impl FsInfo {
    /// get_dot_lustre_dir: <mount>/.lustre
    pub fn dot_lustre_dir(&self) -> Vec<u8> {
        cat!(self.mount_point, b"/.lustre")
    }

    /// get_fid_dir: <mount>/.lustre/fid/ (with its final slash)
    pub fn fid_dir(&self) -> Vec<u8> {
        cat!(self.mount_point, b"/.lustre/fid/")
    }

    /// BuildFidPath: <mount>/.lustre/fid/<FID>
    #[cfg(feature = "fid")]
    pub fn fid_path(&self, id: &EntryId) -> Vec<u8> {
        cat!(self.fid_dir(), id.to_str().as_bytes())
    }

    /// path2id (POSIX: fs_key and the inode number from lstat; FID builds:
    /// llapi_path2fid)
    pub fn path2id(&self, log: &LogState, path: &[u8]) -> Result<EntryId, i32> {
        #[cfg(feature = "fid")]
        {
            let _ = self;
            crate::lustre::path2fid(log, path)
        }
        #[cfg(not(feature = "fid"))]
        match lstat(path) {
            Ok(st) => Ok(EntryId { fs_key: self.fs_key, inode: st.st_ino as u64 }),
            Err(rc) => {
                logs::display(log, LVL_CRIT, "path2id", &cat!(b"ERROR: cannot stat '", path, b"': ", strerror(-rc)));
                Err(rc)
            }
        }
    }

    /// Lustre_GetFullPath: the path of a FID, with its result code; None
    /// in builds that do not address entries by FID
    pub fn fid2path(&self, log: &LogState, id: &EntryId) -> Option<(i32, Vec<u8>)> {
        #[cfg(feature = "fid")]
        return Some(crate::lustre::full_path(log, &self.mount_point, id));
        #[cfg(not(feature = "fid"))]
        {
            let _ = (log, id);
            None
        }
    }

    /// set_fs_info: mount point, name, device, key and root id
    fn set(&mut self, log: &LogState, g: &GlobalConfig, name: &[u8], mountp: &[u8], dev: u64, fsid: libc::fsid_t)
        -> Result<(), i32> {
        if self.mount_point.is_empty() {
            self.mount_point = mountp.to_vec();
            // _set_mount_point: the FIDs of the special directories
            #[cfg(feature = "fid")]
            for (k, dir) in [cat!(mountp, b"/.lustre"), cat!(mountp, b"/.lustre/fid/")].into_iter().enumerate() {
                match self.path2id(log, &dir) {
                    Ok(id) if k == 0 => self.dot_lustre_fid = id,
                    Ok(id) => self.fid_fid = id,
                    Err(rc) => {
                        logs::display(log, LVL_MAJOR, "_set_mount_point", &cat!(b"Error: failed to get FID for special \
                            directory <", dir, b">: ", strerror(rc.abs()), b"."));
                        return Err(rc);
                    }
                }
            }
        }
        self.fsname = name.to_vec();
        self.dev_id = dev;
        self.fs_key = match g.fs_key {
            FSKEY_FSNAME => {
                let k = hash_name(name);
                logs::display(log, LVL_DEBUG, "FSInfo", &cat!(b"fs_key: hash(fsname=", name, format!(")={k:X}")));
                k
            }
            FSKEY_FSID => {
                let k = fsidto64(log, fsid);
                logs::display(log, LVL_DEBUG, "FSInfo", format!("fs_key: fsid as 64={k:X}").as_bytes());
                k
            }
            FSKEY_DEVID => {
                logs::display(log, LVL_DEBUG, "FSInfo", format!("fs_key: devid={dev:X}").as_bytes());
                dev
            }
            other => {
                logs::display(log, LVL_MAJOR, "FSInfo", format!("Invalid fs_key type {other:#x}").as_bytes());
                0
            }
        };
        match self.path2id(log, &g.fs_path) {
            Ok(id) => {
                self.root_id = id;
                Ok(())
            }
            Err(rc) => {
                logs::display(log, LVL_CRIT, "FSInfo", &cat!(b"Failed to get id for root directory ", mountp, b": ",
                    strerror(-rc)));
                Err(rc)
            }
        }
    }

    /// InitFS (POSIX builds): check the filesystem is mounted with the
    /// configured type, and save its identity.
    pub fn init(log: &LogState, g: &GlobalConfig) -> Result<FsInfo, i32> {
        let mut fs = FsInfo::default();
        #[cfg(feature = "lustre")]
        if g.fs_type == b"lustre" {
            crate::lustre::init(log);
        }
        if let Err(rc) = fs.check_fs_info(log, g) {
            logs::display(log, LVL_CRIT, "InitFS", format!("Error {rc} checking Filesystem").as_bytes());
            return Err(rc);
        }
        Ok(fs)
    }

    /// ResetFS: after a change of the filesystem's device id (a remount),
    /// check that it is the same filesystem (by its fs_key kind) and update
    /// the mount point's name, id and device. 0, or non-zero when it changed
    /// or cannot be checked.
    pub fn reset(&mut self, log: &LogState, g: &GlobalConfig) -> i32 {
        const TAG: &str = "FSInfo";
        let changed = |what: &str, old: String, new: String| {
            logs::display(log, LVL_CRIT, TAG, format!("{what} change detected: {old}->{new}").as_bytes());
            logs::alert(log, b"Filesystem changed", &cat!(format!("{what} of '").as_bytes(), g.fs_path,
                format!("' has changed !!! {old}->{new} => EXITING").as_bytes()));
            -1
        };
        match g.fs_key {
            FSKEY_FSNAME => {
                let name = match check_mount(log, &g.fs_path, &g.fs_type, g.check_mounted) {
                    Ok((name, _, _)) => name,
                    Err(rc) => return rc,
                };
                if name != self.fsname {
                    return changed("fsname", String::from_utf8_lossy(&self.fsname).into_owned(),
                        String::from_utf8_lossy(&name).into_owned());
                }
            }
            FSKEY_FSID => {
                let p = cs(&g.fs_path);
                // SAFETY: valid path and buffer.
                let fsid = unsafe {
                    let mut stf: libc::statfs = std::mem::zeroed();
                    if libc::statfs(p.as_ptr(), &mut stf) != 0 {
                        let e = errno();
                        logs::display(log, LVL_CRIT, TAG, &cat!(b"ERROR calling statfs(", g.fs_path, b"): ",
                            strerror(e)));
                        return -e;
                    }
                    stf.f_fsid
                };
                if fsidto64(log, fsid) != self.fs_key {
                    return changed("fsid", format!("{:X}", self.fs_key), format!("{:X}", fsidto64(log, fsid)));
                }
            }
            FSKEY_DEVID => {
                let dev = match check_mount(log, &g.fs_path, &g.fs_type, g.check_mounted) {
                    Ok((_, _, dev)) => dev,
                    Err(rc) => return rc,
                };
                if dev != self.dev_id {
                    return changed("devid", self.dev_id.to_string(), dev.to_string());
                }
            }
            other => {
                logs::display(log, LVL_MAJOR, TAG, format!("Invalid fs_key type {other:#x}").as_bytes());
                return -1;
            }
        }
        // update the other ids
        match self.check_fs_info(log, g) {
            Ok(()) => 0,
            Err(rc) => rc,
        }
    }

    /// check_fs_info(fs_path, fs_type, ..., check_mounted, save_fs=true)
    fn check_fs_info(&mut self, log: &LogState, g: &GlobalConfig) -> Result<(), i32> {
        const TAG: &str = "CheckFS";
        let (name, match_dir, dev) = check_mount(log, &g.fs_path, &g.fs_type, g.check_mounted)?;
        // SAFETY: fsid_t is plain data.
        let mut fsid: libc::fsid_t = unsafe { std::mem::zeroed() };
        if g.fs_key == FSKEY_FSID {
            let md = cs(&match_dir);
            // SAFETY: valid path and buffer.
            unsafe {
                let mut stf: libc::statfs = std::mem::zeroed();
                if libc::statfs(md.as_ptr(), &mut stf) != 0 {
                    let e = errno();
                    logs::display(log, LVL_CRIT, TAG, &cat!(b"ERROR calling statfs(", match_dir, b"): ", strerror(e)));
                    return Err(-e);
                }
                fsid = stf.f_fsid;
            }
            if fsidto64(log, fsid) == 0 {
                logs::display(log, LVL_MAJOR, TAG,
                    b"WARNING: fsid(0) doesn't look significant on this system.It should not be used as fs_key!");
            }
        }
        self.set(log, g, &name, &match_dir, dev, fsid)
    }
}

/// check_fs_info(path, expected_type, ..., check_mounted, save_fs=false):
/// the mount point's checks; (fsname, mount point, device)
pub fn check_mount(log: &LogState, path: &[u8], fs_type: &[u8], check_mounted: bool)
    -> Result<(Vec<u8>, Vec<u8>, u64), i32> {
        const TAG: &str = "CheckFS";
        const MOUNTED: &[u8] = b"/etc/mtab";
        if fs_type.is_empty() {
            logs::display(log, LVL_CRIT, TAG, b"/!\\ ERROR /!\\ No filesystem type specified");
            return Err(libc::EINVAL);
        }
        let cpath = cs(path);
        // SAFETY: realpath(path, NULL) allocates the result, freed below.
        let rpath = unsafe {
            let r = libc::realpath(cpath.as_ptr(), std::ptr::null_mut());
            if r.is_null() {
                let e = errno();
                logs::display(log, LVL_CRIT, TAG, &cat!(format!("Error {e} in realpath("), path, b"): ", strerror(e)));
                return Err(e);
            }
            let v = CStr::from_ptr(r).to_bytes().to_vec();
            libc::free(r as *mut libc::c_void);
            v
        };
        if rpath.len() >= 4096 {
            logs::display(log, LVL_CRIT, TAG, b"Path length is too long!");
            return Err(-libc::ENAMETOOLONG);
        }
        let allow_root = !check_mounted;
        let mut found: Option<(Vec<u8>, Vec<u8>, Vec<u8>)> = None;
        // SAFETY: setmntent/getmntent/endmntent on a FILE we own; the
        // entry's strings are copied before the next call.
        unsafe {
            let fp = libc::setmntent(cs(MOUNTED).as_ptr(), b"r\0".as_ptr() as *const libc::c_char);
            if fp.is_null() {
                let e = errno();
                logs::display(log, LVL_CRIT, TAG, &cat!(b"Error in setmntent(", MOUNTED, b"): ", strerror(e)));
                return Err(-e);
            }
            loop {
                let m = libc::getmntent(fp);
                if m.is_null() {
                    break;
                }
                if (*m).mnt_dir.is_null() {
                    continue;
                }
                let dir = CStr::from_ptr((*m).mnt_dir).to_bytes().to_vec();
                let ty = CStr::from_ptr((*m).mnt_type).to_bytes().to_vec();
                let fsn = CStr::from_ptr((*m).mnt_fsname).to_bytes().to_vec();
                if match_mount_path(log, &rpath, &dir, &ty, &fsn, allow_root) {
                    found = Some((dir, ty, fsn));
                }
            }
            libc::endmntent(fp);
        }
        let Some((match_dir, match_type, match_fs)) = found else {
            logs::display(log, LVL_CRIT, TAG, &cat!(b"No mount entry matches '", rpath, b"' in ", MOUNTED));
            logs::display(log, LVL_CRIT, TAG, b"Set 'check_mounted = no' in configuration to force using root filesystem");
            return Err(-libc::ENOENT);
        };
        logs::display(log, LVL_EVENT, TAG, &cat!(b"'", rpath, b"' matches mount point '", match_dir, b"', type=",
            match_type, b", fs=", match_fs));
        if !lamplighter_config::cvt::eq_nocase(&match_type, &fs_type) {
            if check_mounted {
                logs::display(log, LVL_CRIT, TAG, &cat!(b"/!\\ ERROR /!\\ The specified type for '", rpath, b"' (",
                    fs_type, b") does not match actual filesystem type (", match_type, b")"));
                return Err(-libc::EINVAL);
            }
            logs::display(log, LVL_MAJOR, TAG, &cat!(b"/!\\ WARNING /!\\ The specified type for '", rpath, b"' (",
                fs_type, b") does not match actual filesystem type (", match_type, b")."));
            logs::display(log, LVL_MAJOR, TAG, b"check_mounted is disabled: continuing.");
        }
        let rp = cs(&rpath);
        // SAFETY: valid path and buffer.
        let pathstat = unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::stat(rp.as_ptr(), &mut st) != 0 {
                let e = errno();
                logs::display(log, LVL_CRIT, TAG, &cat!(b"/!\\ ERROR /!\\ Couldn't stat '", rpath, b"': ", strerror(e)));
                return Err(-e);
            }
            st
        };
        let parent = dirname(&match_dir);
        let parentstat = match lstat(&parent) {
            Ok(st) => st,
            Err(rc) => {
                logs::display(log, LVL_CRIT, TAG, &cat!(b"/!\\ ERROR /!\\ Couldn't stat ", parent, b": ", strerror(-rc)));
                return Err(rc);
            }
        };
        if pathstat.st_dev == parentstat.st_dev && check_mounted {
            let dev = parentstat.st_dev as u64;
            let devs = if dev == 0 { "0".to_string() } else { format!("{dev:#x}") };
            logs::display(log, LVL_CRIT, TAG, &cat!(b"/!\\ ERROR /!\\ Filesystem '", match_dir, b"' is not mounted ! dev(",
                parent, b")=dev(", rpath, b")=", devs));
            return Err(-libc::ENOENT);
        }
        let name: Vec<u8> = if cfg!(feature = "lustre") && match_type == b"lustre" {
            match match_fs.windows(2).position(|w| w == b":/") {
                Some(i) => match_fs[i + 2..].to_vec(),
                None => match_fs.clone(),
            }
        } else {
            match_fs.clone()
        };
        Ok((name, match_dir, pathstat.st_dev as u64))
}

/// dirname(3) of a mount point
fn dirname(p: &[u8]) -> Vec<u8> {
    let c = cs(p);
    let mut buf = c.into_bytes_with_nul();
    // SAFETY: dirname works in place on a NUL-terminated buffer we own.
    unsafe {
        let r = libc::dirname(buf.as_mut_ptr() as *mut libc::c_char);
        CStr::from_ptr(r).to_bytes().to_vec()
    }
}

/// match_mount_path
fn match_mount_path(log: &LogState, in_path: &[u8], dir: &[u8], ty: &[u8], fsn: &[u8], allow_root: bool) -> bool {
    if dir == b"/" {
        logs::display(log, LVL_DEBUG, "CheckFS", &cat!(b"Root mountpoint is", if allow_root { "" } else { " NOT" },
            b" allowed for matching ", in_path, b", type=", ty, b", fs=", fsn));
        return allow_root;
    }
    if in_path.starts_with(dir) && matches!(in_path.get(dir.len()), Some(b'/') | None) {
        logs::display(log, LVL_DEBUG, "CheckFS", &cat!(in_path, b" is under mountpoint ", dir, b", type=", ty,
            b", fs=", fsn));
        return true;
    }
    false
}
