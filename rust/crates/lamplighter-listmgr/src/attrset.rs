// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/include/list_mgr.h, src/list_mgr/
// listmgr_common.c (entry_id2pk, pk2entry_id, parsedbtype) and
// src/common/rbh_misc.c (stat2rbh_attrs, uid2str) (Copyright (C)
// CEA/DAM, CeCILL-C).

//! Entry attributes (attr_set_t), as far as the read-only tools use
//! them, and the conversions between entry ids, database keys and values.

use lamplighter_config::attrs::*;

use crate::fsinfo::EntryId;

/// STR_TYPE_*, in obj_type_t order (index 0: none)
pub const TYPE_DB_NAMES: [&str; 8] = ["", "symlink", "dir", "file", "chr", "blk", "fifo", "sock"];

/// db2type (0 when unknown)
pub fn db2type(s: &[u8]) -> usize {
    (1..TYPE_DB_NAMES.len()).find(|&i| lamplighter_config::cvt::eq_nocase(s, TYPE_DB_NAMES[i].as_bytes())).unwrap_or(0)
}

/// entry_id2pk (POSIX: "<fs_key>:<inode>", both in hexadecimal; FID:
/// DFID_NOBRACE)
pub fn id2pk(id: &EntryId) -> String {
    #[cfg(not(feature = "fid"))]
    return format!("{:X}:{:X}", id.fs_key, id.inode);
    #[cfg(feature = "fid")]
    return id.nobrace();
}

/// pk2entry_id (FID: sscanf SFID)
#[cfg(feature = "fid")]
pub fn pk2id(pk: &[u8]) -> Option<EntryId> {
    EntryId::scan_sfid(pk)
}

/// pk2entry_id (POSIX: sscanf "%lX:%LX")
#[cfg(not(feature = "fid"))]
pub fn pk2id(pk: &[u8]) -> Option<EntryId> {
    let s = std::str::from_utf8(lamplighter_config::cstr(pk)).ok()?;
    let (a, b) = s.split_once(':')?;
    let hex = |t: &str| -> Option<u64> {
        let t = t.trim_start();
        let t = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
        let end = t.find(|c: char| !c.is_ascii_hexdigit()).unwrap_or(t.len());
        if end == 0 {
            return None;
        }
        u64::from_str_radix(&t[..end], 16).ok()
    };
    Some(EntryId { fs_key: hex(a)?, inode: hex(b)? })
}

/// A user or group: a name, or a number with uid_gid_as_numbers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Owner {
    pub txt: Vec<u8>,
    pub num: i32,
}

/// stripe_info_t (Lustre builds)
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StripeInfo {
    pub stripe_count: u32,
    pub stripe_size: u32,
    pub pool_name: Vec<u8>,
    pub validator: i32,
}

/// stripe_item_t (Lustre builds)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StripeItem {
    pub ost_idx: u32,
    pub ost_gen: u32,
    pub obj_id: u64,
    pub obj_seq: u64,
}

/// append_stripe_list(brief=true): "ost#<idx>:<object>, ..." ("(none)"
/// without items)
pub fn stripe_list(items: &[StripeItem]) -> Vec<u8> {
    if items.is_empty() {
        return b"(none)".to_vec();
    }
    items.iter().map(|s| format!("ost#{}:{}", s.ost_idx, s.obj_id as u32)).collect::<Vec<_>>().join(", ").into_bytes()
}

/// attr_set_t: the values whose bit is set in `mask` are meaningful.
#[derive(Clone, Debug, Default)]
pub struct AttrSet {
    pub mask: AttrMask,
    pub name: Vec<u8>,
    pub fullpath: Vec<u8>,
    pub uid: Owner,
    pub gid: Owner,
    pub size: u64,
    pub blocks: u64,
    pub type_: Vec<u8>,
    pub creation_time: u64,
    pub last_access: u64,
    pub last_mod: u64,
    pub last_mdchange: u64,
    pub nlink: u64,
    pub mode: u32,
    pub parent_id: EntryId,
    pub depth: u32,
    pub dircount: u32,
    pub avgsize: u64,
    pub projid: u32,
    /// the fileclass list, without the separators of its database form
    pub fileclass: Vec<u8>,
    /// a symbolic link's target
    pub link: Vec<u8>,
    pub md_update: u32,
    pub path_update: u32,
    pub class_update: u32,
    pub rm_time: u32,
    pub invalid: bool,
    pub stripe_info: StripeInfo,
    pub stripe_items: Vec<StripeItem>,
    /// status values, by status manager instance (None: not set)
    pub status: Vec<Option<Vec<u8>>>,
    /// status manager attributes, by index in the registry's attribute
    /// list, as the database returns them (None: not set)
    pub sm_info: Vec<Option<Vec<u8>>>,
}

impl AttrSet {
    pub fn has(&self, index: u32) -> bool {
        crate::schema::mask_test(&self.mask, index)
    }

    /// The entry's type (STR_TYPE_*), if known.
    pub fn known_type(&self) -> Option<&[u8]> {
        self.has(ATTR_INDEX_TYPE).then_some(self.type_.as_slice())
    }

    /// A status manager attribute, if set.
    pub fn sm_info_of(&self, index: u32) -> Option<&[u8]> {
        if self.mask.sm_info & (1u64 << index) == 0 {
            return None;
        }
        self.sm_info.get(index as usize).and_then(|s| s.as_deref())
    }

    /// The status of an instance, if set.
    pub fn status_of(&self, smi: u32) -> Option<&[u8]> {
        if self.mask.status & (1 << smi) == 0 {
            return None;
        }
        self.status.get(smi as usize).and_then(|s| s.as_deref())
    }
}

/// uid2str: the user name, or the number
pub fn uid2str(uid: u32) -> Vec<u8> {
    lamplighter_common_names_uid(uid).unwrap_or_else(|| (uid as i32).to_string().into_bytes())
}

/// gid2str: the group name, or the number
pub fn gid2str(gid: u32) -> Vec<u8> {
    lamplighter_common_names_gid(gid).unwrap_or_else(|| (gid as i32).to_string().into_bytes())
}

fn lamplighter_common_names_uid(uid: u32) -> Option<Vec<u8>> {
    let mut buf = vec![0 as libc::c_char; 16384];
    // SAFETY: valid buffers; the result points into buf.
    unsafe {
        let mut pw: libc::passwd = std::mem::zeroed();
        let mut r: *mut libc::passwd = std::ptr::null_mut();
        if libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), buf.len(), &mut r) == 0 && !r.is_null() {
            let n = std::ffi::CStr::from_ptr(pw.pw_name).to_bytes();
            return Some(n[..n.len().min(127)].to_vec());
        }
    }
    None
}

fn lamplighter_common_names_gid(gid: u32) -> Option<Vec<u8>> {
    let mut buf = vec![0 as libc::c_char; 16384];
    // SAFETY: valid buffers; the result points into buf.
    unsafe {
        let mut gr: libc::group = std::mem::zeroed();
        let mut r: *mut libc::group = std::ptr::null_mut();
        if libc::getgrgid_r(gid, &mut gr, buf.as_mut_ptr(), buf.len(), &mut r) == 0 && !r.is_null() {
            let n = std::ffi::CStr::from_ptr(gr.gr_name).to_bytes();
            return Some(n[..n.len().min(127)].to_vec());
        }
    }
    None
}

/// mode2type
pub fn mode2type(mode: u32) -> Option<&'static str> {
    Some(match mode & libc::S_IFMT {
        libc::S_IFREG => "file",
        libc::S_IFDIR => "dir",
        libc::S_IFLNK => "symlink",
        libc::S_IFCHR => "chr",
        libc::S_IFBLK => "blk",
        libc::S_IFIFO => "fifo",
        libc::S_IFSOCK => "sock",
        _ => return None,
    })
}

/// stat2rbh_attrs(st, attrs, size_info=true)
pub fn stat2attrs(st: &libc::stat, a: &mut AttrSet, uid_gid_as_numbers: bool, last_access_only_atime: bool) {
    a.mask.set_index(ATTR_INDEX_UID);
    a.mask.set_index(ATTR_INDEX_GID);
    if uid_gid_as_numbers {
        a.uid.num = st.st_uid as i32;
        a.gid.num = st.st_gid as i32;
    } else {
        a.uid.txt = uid2str(st.st_uid);
        a.gid.txt = gid2str(st.st_gid);
    }
    a.mask.set_index(ATTR_INDEX_SIZE);
    a.size = st.st_size as u64;
    a.mask.set_index(ATTR_INDEX_BLOCKS);
    a.blocks = st.st_blocks as u64;
    a.mask.set_index(ATTR_INDEX_LAST_ACCESS);
    a.last_access = if last_access_only_atime { st.st_atime as u64 } else { st.st_atime.max(st.st_mtime) as u64 };
    a.mask.set_index(ATTR_INDEX_LAST_MOD);
    a.last_mod = st.st_mtime as u64;
    a.mask.set_index(ATTR_INDEX_LAST_MDCHANGE);
    a.last_mdchange = st.st_ctime as u64;
    if a.has(ATTR_INDEX_CREATION_TIME) {
        if (st.st_ctime as u64) < a.creation_time {
            a.creation_time = st.st_ctime as u64;
        }
    } else {
        a.mask.set_index(ATTR_INDEX_CREATION_TIME);
        a.creation_time = st.st_ctime as u64;
    }
    if let Some(t) = mode2type(st.st_mode) {
        a.mask.set_index(ATTR_INDEX_TYPE);
        a.type_ = t.as_bytes().to_vec();
    }
    a.mask.set_index(ATTR_INDEX_NLINK);
    a.nlink = st.st_nlink as u64;
    a.mask.set_index(ATTR_INDEX_MODE);
    a.mode = st.st_mode & 0o7777;
}

/// Copy one attribute's value (not its mask bit) from `src` to `dst`.
fn copy_value(dst: &mut AttrSet, src: &AttrSet, i: u32) {
    if i & ATTR_INDEX_FLG_STATUS != 0 {
        let k = (i & !ATTR_INDEX_FLG_STATUS) as usize;
        if dst.status.len() <= k {
            dst.status.resize(k + 1, None);
        }
        dst.status[k] = src.status.get(k).cloned().flatten();
        return;
    }
    if i & ATTR_INDEX_FLG_SMINFO != 0 {
        let k = (i & !ATTR_INDEX_FLG_SMINFO) as usize;
        if dst.sm_info.len() <= k {
            dst.sm_info.resize(k + 1, None);
        }
        dst.sm_info[k] = src.sm_info.get(k).cloned().flatten();
        return;
    }
    match i {
        ATTR_INDEX_PARENT_ID => dst.parent_id = src.parent_id,
        ATTR_INDEX_NAME => dst.name = src.name.clone(),
        ATTR_INDEX_PATH_UPDATE => dst.path_update = src.path_update,
        ATTR_INDEX_FULLPATH => dst.fullpath = src.fullpath.clone(),
        ATTR_INDEX_DEPTH => dst.depth = src.depth,
        ATTR_INDEX_DIRCOUNT => dst.dircount = src.dircount,
        ATTR_INDEX_AVGSIZE => dst.avgsize = src.avgsize,
        ATTR_INDEX_UID => dst.uid = src.uid.clone(),
        ATTR_INDEX_GID => dst.gid = src.gid.clone(),
        ATTR_INDEX_PROJID => dst.projid = src.projid,
        ATTR_INDEX_SIZE => dst.size = src.size,
        ATTR_INDEX_BLOCKS => dst.blocks = src.blocks,
        ATTR_INDEX_CREATION_TIME => dst.creation_time = src.creation_time,
        ATTR_INDEX_LAST_ACCESS => dst.last_access = src.last_access,
        ATTR_INDEX_LAST_MOD => dst.last_mod = src.last_mod,
        ATTR_INDEX_LAST_MDCHANGE => dst.last_mdchange = src.last_mdchange,
        ATTR_INDEX_TYPE => dst.type_ = src.type_.clone(),
        ATTR_INDEX_MODE => dst.mode = src.mode,
        ATTR_INDEX_NLINK => dst.nlink = src.nlink,
        ATTR_INDEX_MD_UPDATE => dst.md_update = src.md_update,
        ATTR_INDEX_INVALID => dst.invalid = src.invalid,
        ATTR_INDEX_FILECLASS => dst.fileclass = src.fileclass.clone(),
        ATTR_INDEX_CLASS_UPDATE => dst.class_update = src.class_update,
        ATTR_INDEX_STRIPE_INFO => dst.stripe_info = src.stripe_info.clone(),
        ATTR_INDEX_STRIPE_ITEMS => dst.stripe_items = src.stripe_items.clone(),
        ATTR_INDEX_LINK => dst.link = src.link.clone(),
        ATTR_INDEX_RM_TIME => dst.rm_time = src.rm_time,
        _ => {}
    }
}

/// ListMgr_MergeAttrSets: the attributes of `src` that `dst` does not
/// have (all of them with `update`) are copied to `dst`.
pub fn merge(s: &crate::schema::Schema, dst: &mut AttrSet, src: &AttrSet, update: bool) {
    let mut cookie = -1;
    while let Some(i) = s.attr_index_iter(0, &mut cookie) {
        if (update || !dst.has(i)) && src.has(i) {
            copy_value(dst, src, i);
            dst.mask.set_index(i);
        }
    }
}

/// Whether one attribute differs between two sets (diff_union, and the
/// status pointers C compares: its status strings are interned).
fn value_differs(s: &crate::schema::Schema, a: &AttrSet, b: &AttrSet, i: u32, numbers: bool) -> bool {
    let c = lamplighter_config::cstr;
    if i & ATTR_INDEX_FLG_STATUS != 0 {
        let k = (i & !ATTR_INDEX_FLG_STATUS) as usize;
        return a.status.get(k).cloned().flatten() != b.status.get(k).cloned().flatten();
    }
    if i & ATTR_INDEX_FLG_SMINFO != 0 {
        use lamplighter_config::smi::DbType;
        let k = (i & !ATTR_INDEX_FLG_SMINFO) as usize;
        let (x, y) = (a.sm_info.get(k).cloned().flatten().unwrap_or_default(),
                      b.sm_info.get(k).cloned().flatten().unwrap_or_default());
        return match s.reg.attrs[k].def.db_type {
            DbType::Text | DbType::EnumFtype => c(&x) != c(&y),
            _ => {
                let n = |v: &[u8]| String::from_utf8_lossy(c(v)).trim().parse::<i64>().unwrap_or(0);
                n(&x) != n(&y)
            }
        };
    }
    match i {
        ATTR_INDEX_PARENT_ID => a.parent_id != b.parent_id,
        ATTR_INDEX_NAME => c(&a.name) != c(&b.name),
        ATTR_INDEX_PATH_UPDATE => a.path_update != b.path_update,
        ATTR_INDEX_FULLPATH => c(&a.fullpath) != c(&b.fullpath),
        ATTR_INDEX_DEPTH => a.depth != b.depth,
        ATTR_INDEX_DIRCOUNT => a.dircount != b.dircount,
        ATTR_INDEX_AVGSIZE => a.avgsize != b.avgsize,
        ATTR_INDEX_UID | ATTR_INDEX_GID => {
            let (x, y) = if i == ATTR_INDEX_UID { (&a.uid, &b.uid) } else { (&a.gid, &b.gid) };
            if numbers { x.num != y.num } else { c(&x.txt) != c(&y.txt) }
        }
        ATTR_INDEX_PROJID => a.projid != b.projid,
        ATTR_INDEX_SIZE => a.size != b.size,
        ATTR_INDEX_BLOCKS => a.blocks != b.blocks,
        // unsigned int fields in C
        ATTR_INDEX_CREATION_TIME => a.creation_time as u32 != b.creation_time as u32,
        ATTR_INDEX_LAST_ACCESS => a.last_access as u32 != b.last_access as u32,
        ATTR_INDEX_LAST_MOD => a.last_mod as u32 != b.last_mod as u32,
        ATTR_INDEX_LAST_MDCHANGE => a.last_mdchange as u32 != b.last_mdchange as u32,
        ATTR_INDEX_TYPE => c(&a.type_) != c(&b.type_),
        ATTR_INDEX_MODE => a.mode as u16 != b.mode as u16,
        ATTR_INDEX_NLINK => a.nlink as u32 != b.nlink as u32,
        ATTR_INDEX_MD_UPDATE => a.md_update != b.md_update,
        ATTR_INDEX_INVALID => a.invalid != b.invalid,
        ATTR_INDEX_FILECLASS => c(&a.fileclass) != c(&b.fileclass),
        ATTR_INDEX_CLASS_UPDATE => a.class_update != b.class_update,
        ATTR_INDEX_STRIPE_INFO => {
            let (x, y) = (&a.stripe_info, &b.stripe_info);
            x.stripe_size != y.stripe_size || x.stripe_count != y.stripe_count || x.validator != y.validator
                || c(&x.pool_name) != c(&y.pool_name)
        }
        ATTR_INDEX_STRIPE_ITEMS => a.stripe_items != b.stripe_items,
        ATTR_INDEX_LINK => c(&a.link) != c(&b.link),
        ATTR_INDEX_RM_TIME => a.rm_time != b.rm_time,
        _ => false,
    }
}

/// ListMgr_WhatDiff: the attributes both sets have, with other values
pub fn what_diff(s: &crate::schema::Schema, tgt: &AttrSet, src: &AttrSet, numbers: bool) -> AttrMask {
    let mut out = AttrMask::NULL;
    let mut cookie = -1;
    while let Some(i) = s.attr_index_iter(0, &mut cookie) {
        if tgt.has(i) && src.has(i) && value_differs(s, tgt, src, i, numbers) {
            out.set_index(i);
        }
    }
    out
}

/// print_attrs(brief=true): "path='...',parent=...,type=...,<status>=...",
/// the attributes in both the set and `over` (all of the set's when
/// `over` is empty). C's loop over the status managers reused its index
/// for their info attributes, skipping the instances after one whose info
/// was printed: each one is printed here.
pub fn print_attrs_brief(s: &crate::schema::Schema, a: &AttrSet, over: &AttrMask, numbers: bool) -> Vec<u8> {
    let mut m = a.mask;
    if over.std != 0 || over.status != 0 || over.sm_info != 0 {
        m = AttrMask { std: m.std & over.std, status: m.status & over.status, sm_info: m.sm_info & over.sm_info };
    }
    let has = |i: u32| m.std & (1 << i) != 0;
    let cstr = lamplighter_config::cstr;
    let mut o: Vec<u8> = Vec::new();
    let put = |o: &mut Vec<u8>, parts: &[&[u8]]| {
        for p in parts {
            o.extend_from_slice(p);
        }
        o.push(b',');
    };
    if has(ATTR_INDEX_FULLPATH) {
        put(&mut o, &[b"path='", cstr(&a.fullpath), b"'"]);
    } else if has(ATTR_INDEX_NAME) {
        put(&mut o, &[b"name='", cstr(&a.name), b"'"]);
    }
    if has(ATTR_INDEX_PARENT_ID) {
        put(&mut o, &[b"parent=", a.parent_id.to_str().as_bytes()]);
    }
    if has(ATTR_INDEX_TYPE) {
        put(&mut o, &[b"type=", cstr(&a.type_)]);
    }
    if has(ATTR_INDEX_NLINK) {
        put(&mut o, &[format!("nlink={}", a.nlink as u32).as_bytes()]);
    }
    if has(ATTR_INDEX_MODE) {
        // "%#o"
        let mode = if a.mode == 0 { "0".to_string() } else { format!("0{:o}", a.mode) };
        put(&mut o, &[b"mode=", mode.as_bytes()]);
    }
    for (i, key, own) in [(ATTR_INDEX_UID, "owner", &a.uid), (ATTR_INDEX_GID, "group", &a.gid)] {
        if has(i) {
            if numbers {
                put(&mut o, &[format!("{key}={}", own.num).as_bytes()]);
            } else {
                put(&mut o, &[key.as_bytes(), b"=", cstr(&own.txt)]);
            }
        }
    }
    let num = |o: &mut Vec<u8>, i: u32, key: &str, v: u64| {
        if m.std & (1 << i) != 0 {
            o.extend_from_slice(format!("{key}={v},").as_bytes());
        }
    };
    num(&mut o, ATTR_INDEX_SIZE, "size", a.size);
    num(&mut o, ATTR_INDEX_BLOCKS, "blocks", a.blocks);
    num(&mut o, ATTR_INDEX_DEPTH, "depth", a.depth as u64);
    num(&mut o, ATTR_INDEX_DIRCOUNT, "dircount", a.dircount as u64);
    num(&mut o, ATTR_INDEX_LAST_ACCESS, "access", a.last_access as u32 as u64);
    num(&mut o, ATTR_INDEX_LAST_MOD, "modif", a.last_mod as u32 as u64);
    num(&mut o, ATTR_INDEX_LAST_MDCHANGE, "change", a.last_mdchange as u32 as u64);
    num(&mut o, ATTR_INDEX_CREATION_TIME, "creation", a.creation_time as u32 as u64);
    if cfg!(feature = "lustre") {
        if has(ATTR_INDEX_STRIPE_ITEMS) {
            put(&mut o, &[b"stripes={", &stripe_list(&a.stripe_items), b"}"]);
        }
        if has(ATTR_INDEX_STRIPE_INFO) {
            put(&mut o, &[format!("stripe_count={},stripe_size={}", a.stripe_info.stripe_count,
                a.stripe_info.stripe_size).as_bytes()]);
            if !cstr(&a.stripe_info.pool_name).is_empty() {
                put(&mut o, &[b"ost_pool=", cstr(&a.stripe_info.pool_name)]);
            }
        }
    }
    for (i, smi) in s.reg.instances.iter().enumerate() {
        if m.status & (1 << i) != 0 {
            let v = a.status.get(i).cloned().flatten().unwrap_or_default();
            put(&mut o, &[&smi.user_name, b"=", cstr(&v)]);
        }
        for (k, def) in smi.sm.info.iter().enumerate() {
            let idx = smi.sm_info_offset + k as u32;
            if m.sm_info & (1u64 << idx) == 0 {
                continue;
            }
            let raw = a.sm_info.get(idx as usize).cloned().flatten().unwrap_or_default();
            let v = cstr(&raw);
            let shown: Vec<u8> = match def.db_type {
                lamplighter_config::smi::DbType::Text => [b"'", v, b"'"].concat(),
                lamplighter_config::smi::DbType::Bool => {
                    let t = String::from_utf8_lossy(v).trim().parse::<i64>().unwrap_or(0);
                    if t != 0 { b"1".to_vec() } else { b"0".to_vec() }
                }
                _ => v.to_vec(),
            };
            put(&mut o, &[s.reg.attrs[idx as usize].user_attr_name.as_slice(), b"=", &shown]);
        }
    }
    if has(ATTR_INDEX_LINK) {
        put(&mut o, &[b"lnk='", cstr(&a.link), b"'"]);
    }
    // the final ','
    o.pop();
    o
}
