// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/chglog_reader/chglog_reader.c
// (Copyright (C) CEA/DAM, Copyright 2013 Cray Inc., CeCILL-C).

//! The Lustre MDT changelog reader (stage 5c): one thread per MDT reads
//! records through liblustreapi, merges or drops the redundant ones in a
//! queue, and pushes the others to the entry pipeline; once a record is
//! in the database, the pipeline's CHGLOG_CLR stage calls back here to
//! acknowledge (clear) it and to record how far the reader got.

use std::collections::VecDeque;
use std::ffi::CString;
use std::os::raw::{c_char, c_int, c_longlong, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use lamplighter_config::cat;
use lamplighter_config::chglogcfg::ChglogConfig;
use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_DEBUG, LVL_EVENT, LVL_FULL, LVL_MAJOR, LVL_VERB};
use lamplighter_listmgr::fsinfo::EntryId;
use lamplighter_listmgr::lmgr::Lmgr;

use crate::entryproc::EntryProcessor;
use crate::pipeline::{Op, STAGE_GET_INFO_DB};
use crate::now;

const TAG: &str = "ChangeLog";

// --- Lustre's changelog records (lustre_user.h, Lustre 2.17) ----------------

pub const CL_MARK: u32 = 0;
pub const CL_CREATE: u32 = 1;
pub const CL_MKDIR: u32 = 2;
pub const CL_HARDLINK: u32 = 3;
pub const CL_SOFTLINK: u32 = 4;
pub const CL_MKNOD: u32 = 5;
pub const CL_UNLINK: u32 = 6;
pub const CL_RMDIR: u32 = 7;
pub const CL_RENAME: u32 = 8;
pub const CL_EXT: u32 = 9;
pub const CL_OPEN: u32 = 10;
pub const CL_CLOSE: u32 = 11;
pub const CL_LAYOUT: u32 = 12;
pub const CL_TRUNC: u32 = 13;
pub const CL_SETATTR: u32 = 14;
pub const CL_XATTR: u32 = 15;
pub const CL_HSM: u32 = 16;
pub const CL_MTIME: u32 = 17;
pub const CL_CTIME: u32 = 18;
pub const CL_ATIME: u32 = 19;
pub const CL_MIGRATE: u32 = 20;
pub const CL_LAST: u32 = 25;

pub const CLF_VERSION: u16 = 0x1000;
pub const CLF_RENAME: u16 = 0x2000;
pub const CLF_JOBID: u16 = 0x4000;
pub const CLF_EXTRA_FLAGS: u16 = 0x8000;
pub const CLF_FLAGMASK: u16 = 0x0fff;
pub const CLF_SUPPORTED: u16 = CLF_VERSION | CLF_RENAME | CLF_JOBID | CLF_EXTRA_FLAGS;
pub const CLF_UNLINK_LAST: u16 = 0x1;
pub const CLF_UNLINK_HSM_EXISTS: u16 = 0x2;
pub const CLF_RENAME_LAST: u16 = 0x1;
pub const CLF_RENAME_LAST_EXISTS: u16 = 0x2;
pub const CLF_HSM_DIRTY: u16 = 0x1;
const CLFE_UIDGID: u64 = 0x1;
const CLFE_NID: u64 = 0x2;
const CLFE_OPEN: u64 = 0x4;
const CLFE_XATTR: u64 = 0x8;
const CLFE_NID_BE: u64 = 0x10;
const CLFE_SUPPORTED: u64 = CLFE_UIDGID | CLFE_NID | CLFE_OPEN | CLFE_XATTR | CLFE_NID_BE;

const CHANGELOG_FLAG_FOLLOW: c_int = 0x1;
const CHANGELOG_FLAG_BLOCK: c_int = 0x2;
const CHANGELOG_FLAG_JOBID: c_int = 0x4;

/// sizeof(struct changelog_rec) and its extensions
const REC_SIZE: usize = 64;
const EXT_RENAME: usize = 32;
const EXT_JOBID: usize = 32;
const EXT_EXTRA_FLAGS: usize = 8;
const EXT_UIDGID: usize = 16;
const EXT_NID: usize = 24;
const EXT_OPENMODE: usize = 4;
const EXT_XATTR: usize = 256;
/// NAME_MAX, where changelog_rec_sname stops looking for the name's end
const NAME_MAX: usize = 255;

/// changelog_type2str (NULL, printed "(null)", out of range)
pub fn type2str(t: u32) -> &'static str {
    const NAMES: [&str; CL_LAST as usize] = ["MARK", "CREAT", "MKDIR", "HLINK", "SLINK", "MKNOD", "UNLNK", "RMDIR",
        "RENME", "RNMTO", "OPEN", "CLOSE", "LYOUT", "TRUNC", "SATTR", "XATTR", "HSM", "MTIME", "CTIME", "ATIME",
        "MIGRT", "FLRW", "RESYNC", "GXATR", "NOPEN"];
    NAMES.get(t as usize).copied().unwrap_or("(null)")
}

/// cltime2sec, cltime2nsec
pub fn cltime2sec(t: u64) -> u64 {
    t >> 30
}
pub fn cltime2nsec(t: u64) -> u32 {
    (t & ((1 << 30) - 1)) as u32
}

/// fid_is_sane
pub fn fid_is_sane(f: &EntryId) -> bool {
    let s = f.seq;
    (s >= 0x2_0000_0000 && f.ver == 0) || (12..=0xffff_ffff).contains(&s) || (0x1_0000_0000..=0x1_ffff_ffff).contains(&s)
        || (s > 0 && s <= 11)
}

fn fid_is_zero(f: &EntryId) -> bool {
    f.seq == 0 && f.oid == 0 && f.ver == 0
}

/// A changelog record (struct changelog_rec and what follows it), owned
#[derive(Clone, Debug, Default)]
pub struct ClRec {
    pub namelen: u16,
    pub flags: u16,
    pub type_: u32,
    pub index: u64,
    pub time: u64,
    pub tfid: EntryId,
    pub pfid: EntryId,
    /// the rename extension (CLF_RENAME): cr_sfid, cr_spfid
    pub sfid: EntryId,
    pub spfid: EntryId,
    /// the jobid extension (CLF_JOBID)
    pub jobid: Vec<u8>,
    /// the cr_namelen bytes at changelog_rec_name(): the name, and for a
    /// rename record a NUL and the source name
    pub raw_name: Vec<u8>,
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_ne_bytes([b[o], b[o + 1]])
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_ne_bytes(b[o..o + 4].try_into().expect("4 bytes"))
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_ne_bytes(b[o..o + 8].try_into().expect("8 bytes"))
}
fn fid_at(b: &[u8], o: usize) -> EntryId {
    EntryId { seq: u64_at(b, o), oid: u32_at(b, o + 8), ver: u32_at(b, o + 12) }
}

/// changelog_rec_offset
fn rec_offset(crf: u16, cref: u64) -> usize {
    let mut size = REC_SIZE;
    if crf & CLF_RENAME != 0 {
        size += EXT_RENAME;
    }
    if crf & CLF_JOBID != 0 {
        size += EXT_JOBID;
    }
    if crf & CLF_EXTRA_FLAGS != 0 {
        size += EXT_EXTRA_FLAGS;
        if cref & CLFE_UIDGID != 0 {
            size += EXT_UIDGID;
        }
        if cref & CLFE_NID != 0 {
            size += EXT_NID;
        }
        if cref & CLFE_OPEN != 0 {
            size += EXT_OPENMODE;
        }
        if cref & CLFE_XATTR != 0 {
            size += EXT_XATTR;
        }
    }
    size
}

impl ClRec {
    /// A record as liblustreapi gives it (`rec` points to a struct
    /// changelog_rec followed by its extensions and name).
    ///
    /// # Safety
    /// `rec` must point to a valid record from llapi_changelog_recv.
    pub unsafe fn from_raw(rec: *const u8) -> ClRec {
        let head = std::slice::from_raw_parts(rec, REC_SIZE);
        let namelen = u16_at(head, 0);
        let flags = u16_at(head, 2);
        let cref = if flags & CLF_EXTRA_FLAGS != 0 {
            let o = rec_offset(flags & (CLF_VERSION | CLF_RENAME | CLF_JOBID), 0);
            u64_at(std::slice::from_raw_parts(rec, o + 8), o)
        } else {
            0
        };
        let name_off = rec_offset(flags & CLF_SUPPORTED, cref & CLFE_SUPPORTED);
        let all = std::slice::from_raw_parts(rec, name_off + namelen as usize);
        let mut r = ClRec {
            namelen,
            flags,
            type_: u32_at(all, 4),
            index: u64_at(all, 8),
            time: u64_at(all, 24),
            tfid: fid_at(all, 32),
            pfid: fid_at(all, 48),
            raw_name: all[name_off..].to_vec(),
            ..ClRec::default()
        };
        let mut o = REC_SIZE;
        if flags & CLF_RENAME != 0 {
            r.sfid = fid_at(all, o);
            r.spfid = fid_at(all, o + 16);
            o += EXT_RENAME;
        }
        if flags & CLF_JOBID != 0 {
            r.jobid = lamplighter_config::cstr(&all[o..o + EXT_JOBID]).to_vec();
        }
        r
    }

    /// rh_get_cl_cr_name(), as a C string
    pub fn name(&self) -> &[u8] {
        lamplighter_config::cstr(&self.raw_name)
    }

    /// changelog_rec_sname, changelog_rec_snamelen
    pub fn sname(&self) -> &[u8] {
        let n = self.name().len().min(NAME_MAX + 1);
        let start = (n + 1).min(self.raw_name.len());
        &self.raw_name[start..]
    }

    /// "%.*s" of the name with cr_namelen: up to the first NUL
    fn name_printed(&self) -> &[u8] {
        self.name()
    }
}

// --- liblustreapi ------------------------------------------------------------

#[link(name = "lustreapi")]
extern "C" {
    fn llapi_changelog_start(priv_: *mut *mut c_void, flags: c_int, mdtname: *const c_char, startrec: c_longlong)
        -> c_int;
    fn llapi_changelog_fini(priv_: *mut *mut c_void) -> c_int;
    fn llapi_changelog_recv(priv_: *mut c_void, rech: *mut *mut u8) -> c_int;
    fn llapi_changelog_free(rech: *mut *mut u8) -> c_int;
    fn llapi_changelog_clear(mdtname: *const c_char, idstr: *const c_char, endrec: c_longlong) -> c_int;
}

fn cs(s: &[u8]) -> CString {
    CString::new(lamplighter_config::cstr(s)).unwrap_or_default()
}

// --- the reader --------------------------------------------------------------

/// struct timeval
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tv {
    pub sec: i64,
    pub usec: i64,
}

fn gettimeofday() -> Tv {
    let mut tv = libc::timeval { tv_sec: 0, tv_usec: 0 };
    // SAFETY: a valid timeval
    unsafe { libc::gettimeofday(&mut tv, std::ptr::null_mut()) };
    Tv { sec: tv.tv_sec as i64, usec: tv.tv_usec as i64 }
}

/// struct rec_stats
#[derive(Clone, Copy, Debug, Default)]
pub struct RecStats {
    pub rec_id: u64,
    pub rec_time: Tv,
    pub step_time: Tv,
    pub last_report_rec_id: u64,
    pub last_report_rec_time: Tv,
}

impl RecStats {
    /// update_rec_stats
    fn update(&mut self, rec: &ClRec) {
        self.rec_id = rec.index;
        self.rec_time = Tv { sec: cltime2sec(rec.time) as i64, usec: (cltime2nsec(rec.time) / 1000) as i64 };
        self.step_time = gettimeofday();
        if self.last_report_rec_id == 0 {
            self.last_report_rec_id = self.rec_id.wrapping_sub(1);
            self.last_report_rec_time = self.rec_time;
        }
    }
}

/// What a reader shares with the pipeline (its callback) and the stats
#[derive(Debug, Default)]
pub struct Stats {
    pub nb_read: u64,
    pub interesting_records: u64,
    pub suppressed_records: u64,
    pub clears_behind: u64,
    pub clears_behind_reported: i64,
    pub last_read: RecStats,
    pub last_push: RecStats,
    pub last_commit: RecStats,
    pub last_commit_update: RecStats,
    pub last_clear: RecStats,
    pub nb_reopen: u32,
    pub last_reopen: u32,
    pub op_queue_count: u32,
    pub cl_counters: [u64; CL_LAST as usize],
    pub cl_reported: [u64; CL_LAST as usize],
    pub last_report: i64,
}

/// One MDT's reader (reader_thr_info_t), as the pipeline sees it
#[derive(Debug)]
pub struct Reader {
    pub thr_index: usize,
    pub mdtdevice: Vec<u8>,
    pub mdt_name: Vec<u8>,
    pub reader_id: Vec<u8>,
    pub force_stop: AtomicBool,
    pub stats: Mutex<Stats>,
    log: LogState,
    cfg: Arc<Shared>,
}

/// The configuration as the readers change it (C's cl_reader_config:
/// the LU-543 and LU-1331 options are set when the records show them)
#[derive(Debug)]
pub struct Shared {
    pub cfg: Mutex<ChglogConfig>,
    pub one_shot: bool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A changelog operation's own information (op_extra_info_t and the
/// changelog fields of entry_proc_op_t)
#[derive(Clone, Debug)]
pub struct ClOp {
    pub rec: ClRec,
    pub mdt: Vec<u8>,
    pub reader: Arc<Reader>,
    pub check_if_last_entry: bool,
    pub get_fid_from_db: bool,
    pub inserted: i64,
}

const PLR_FLG_FREE2: u32 = 0x1;
const CHECK_IF_LAST_ENTRY: u32 = 0x2;
const GET_FID_FROM_DB: u32 = 0x4;

/// CL_LAST_* variables (list_mgr.h)
const CL_LAST_READ_REC: &str = "CL_LastRead";
const CL_LAST_PUSHED_REC: &str = "CL_LastPushed";
const CL_LAST_COMMITTED_REC: &str = "CL_LastCommit";
const CL_LAST_CLEARED_REC: &str = "CL_LastCleared";
const CL_DIFF_INTERVAL: &str = "CL_DiffInt";
const CL_COUNT_PREFIX: &str = "CL_Count";
const CL_DIFF_PREFIX: &str = "CL_Diff";
const CL_LAST_READ_REC_ID_OLD: &str = "ChangelogLastId";
const CL_LAST_READ_REC_TIME_OLD: &str = "ChangelogLastRecTime";
const CL_LAST_READ_TIME_OLD: &str = "ChangelogLastTime";
const CL_DIFF_INTERVAL_OLD: &str = "ChangelogDiffInt";
const CL_COUNT_PREFIX_OLD: &str = "ChangelogCount";
const CL_DIFF_PREFIX_OLD: &str = "ChangelogDiff";
const CL_LAST_COMMITTED_OLD: &str = "ChangelogLastCommit";

/// str2bigint: a decimal number (sscanf "%lld"), -1 when there is none
/// or something follows it
fn str2bigint(s: &[u8]) -> i64 {
    let t = std::str::from_utf8(s).unwrap_or("").trim_start();
    let end = t.char_indices().find(|&(i, c)| !(c.is_ascii_digit() || (i == 0 && (c == '-' || c == '+'))))
        .map_or(t.len(), |(i, _)| i);
    match t[..end].parse::<i64>() {
        Ok(v) if t[end..].is_empty() => v,
        _ => -1,
    }
}

impl Reader {
    fn display(&self, level: i32, msg: &[u8]) {
        logs::display(&self.log, level, TAG, msg);
    }

    /// clear_changelog_records (with the stats locked)
    fn clear_records(&self, st: &mut Stats) -> i32 {
        // no record ever committed: a clear of record 0 would clear all
        if st.last_commit.rec_id == 0 {
            return 0;
        }
        // the MDT only accepts a clear that advances the reader's pointer
        if st.last_commit.rec_id <= st.last_clear.rec_id {
            return 0;
        }
        let dev = String::from_utf8_lossy(&self.mdtdevice).into_owned();
        let rid = String::from_utf8_lossy(&self.reader_id).into_owned();
        let id = st.last_commit.rec_id;
        self.display(LVL_DEBUG, format!("{dev}: acknowledging ChangeLog records up to #{id}").as_bytes());
        self.display(LVL_FULL, format!("llapi_changelog_clear('{dev}', '{rid}', {id})").as_bytes());
        // SAFETY: C strings
        let rc = unsafe { llapi_changelog_clear(cs(&self.mdtdevice).as_ptr(), cs(&self.reader_id).as_ptr(), id as i64) };
        if rc == -libc::EINVAL {
            // already cleared further by another process with the same
            // reader id: counted, reported at most once a minute
            let t = now();
            st.clears_behind += 1;
            if t - st.clears_behind_reported >= 60 {
                self.display(LVL_VERB, format!("{dev}: changelog already cleared beyond #{id} for reader '{rid}' ({} \
                    such clears so far)", st.clears_behind).as_bytes());
                st.clears_behind_reported = t;
            }
            st.last_clear.rec_id = id;
            st.last_clear.rec_time = st.last_commit.rec_time;
            st.last_clear.step_time = gettimeofday();
            return 0;
        }
        if rc != 0 {
            self.display(LVL_CRIT, format!("ERROR: llapi_changelog_clear(\"{dev}\", \"{rid}\", {id}) returned {rc}")
                .as_bytes());
            return rc;
        }
        st.last_clear.rec_id = id;
        st.last_clear.rec_time = st.last_commit.rec_time;
        st.last_clear.step_time = gettimeofday();
        0
    }

    /// store_rec_stats
    fn store_rec_stats(&self, lmgr: &mut Lmgr, prefix: &str, rs: &RecStats) -> i32 {
        if rs.rec_id == 0 {
            return 0;
        }
        let mdt = String::from_utf8_lossy(&self.mdt_name);
        let var = format!("{prefix}_{mdt}");
        let val = format!("{}:{}.{}:{}.{}", rs.rec_id, rs.rec_time.sec as u64, rs.rec_time.usec as u64,
                          rs.step_time.sec as u64, rs.step_time.usec as u64);
        if lmgr.set_var(&var, val.as_bytes()).is_err() {
            self.display(LVL_MAJOR, format!("Failed to save {prefix} record stats for {mdt}").as_bytes());
            return -libc::EIO;
        }
        0
    }

    /// store_last_commit
    fn store_last_commit(&self, lmgr: &mut Lmgr, st: &mut Stats, force: bool) -> bool {
        let cfg = lock(&self.cfg.cfg);
        let (max_delta, max_delay) = (cfg.commit_update_max_delta, cfg.commit_update_max_delay);
        drop(cfg);
        let delta_id = st.last_commit.rec_id.wrapping_sub(st.last_commit_update.rec_id) as i64;
        let delta_sec = st.last_commit.step_time.sec - st.last_commit_update.step_time.sec;
        if !force && delta_id < max_delta && delta_sec < max_delay {
            return false;
        }
        let rs = st.last_commit;
        if self.store_rec_stats(lmgr, CL_LAST_COMMITTED_REC, &rs) != 0 {
            return false;
        }
        st.last_commit_update.rec_id = st.last_commit.rec_id;
        st.last_commit_update.rec_time = st.last_commit.rec_time;
        st.last_commit_update.step_time = gettimeofday();
        true
    }

    /// log_record_callback: the record is in the database
    pub fn record_committed(&self, lmgr: &mut Lmgr, rec: &ClRec) -> i32 {
        let mut st = lock(&self.stats);
        // it only moves forward: the MDT rejects a clear below one it
        // accepted
        if rec.index > st.last_commit.rec_id {
            st.last_commit.update(rec);
        }
        let saved = self.store_last_commit(lmgr, &mut st, false);
        let batch = lock(&self.cfg.cfg).batch_ack_count;
        if batch > 1 && rec.index < st.last_push.rec_id
            && rec.index.wrapping_sub(st.last_clear.rec_id) < batch as u64 {
            self.display(LVL_FULL, format!("callback - {} cl_record: {}, last_cleared: {}, last_pushed: {}",
                String::from_utf8_lossy(&self.mdtdevice), rec.index, st.last_clear.rec_id, st.last_push.rec_id)
                .as_bytes());
            return 0;
        }
        let rc = self.clear_records(&mut st);
        // always save the last commit after clearing records
        if !saved {
            self.store_last_commit(lmgr, &mut st, true);
        }
        rc
    }

    /// drop_deprecated_changelog_vars
    fn drop_deprecated_vars(&self, lmgr: &mut Lmgr) {
        let mdt = String::from_utf8_lossy(&self.mdt_name);
        let _ = lmgr.del_var(&format!("{CL_LAST_COMMITTED_OLD}_{mdt}"));
        for v in [CL_LAST_READ_REC_ID_OLD, CL_LAST_READ_REC_TIME_OLD, CL_LAST_READ_TIME_OLD, CL_LAST_COMMITTED_OLD,
                  CL_DIFF_INTERVAL_OLD] {
            let _ = lmgr.del_var(v);
        }
        for i in 0..CL_LAST {
            let _ = lmgr.del_var(&format!("{CL_COUNT_PREFIX_OLD}_{}", type2str(i)));
            let _ = lmgr.del_var(&format!("{CL_DIFF_PREFIX_OLD}_{}", type2str(i)));
        }
    }

    /// retrieve_old_commit
    fn retrieve_old_commit(&self, lmgr: &mut Lmgr) -> u64 {
        let mdt = String::from_utf8_lossy(&self.mdt_name).into_owned();
        let var = format!("{CL_LAST_COMMITTED_OLD}_{mdt}");
        let Ok(v) = lmgr.get_var(&var) else { return 0 };
        // (C read it into a 128-byte buffer)
        let v = &v[..v.len().min(127)];
        let rec_id = match str2bigint(v) {
            -1 => 0,
            x => x as u64,
        };
        self.display(LVL_EVENT, format!("Old variable '{var}' detected: replacing it by '{CL_LAST_COMMITTED_REC}_{mdt}'")
            .as_bytes());
        let rs = RecStats { rec_id, ..RecStats::default() };
        if self.store_rec_stats(lmgr, CL_LAST_COMMITTED_REC, &rs) == 0 {
            self.drop_deprecated_vars(lmgr);
        }
        rec_id
    }

    /// retrieve_last_commit
    fn retrieve_last_commit(&self, lmgr: &mut Lmgr) -> u64 {
        let mdt = String::from_utf8_lossy(&self.mdt_name);
        let Ok(v) = lmgr.get_var(&format!("{CL_LAST_COMMITTED_REC}_{mdt}")) else {
            return self.retrieve_old_commit(lmgr);
        };
        let Some(tok) = v.split(|&c| c == b':').find(|t| !t.is_empty()) else { return 0 };
        match str2bigint(tok) {
            -1 => 0,
            x => x as u64,
        }
    }

    /// log_close
    fn log_close(&self, hdlr: &mut *mut c_void) -> i32 {
        // SAFETY: a handle from llapi_changelog_start
        let rc = unsafe { llapi_changelog_fini(hdlr) };
        if rc != 0 {
            self.display(LVL_CRIT, format!("Error {rc} closing changelog: {}", crate::strerror(rc.abs())).as_bytes());
        }
        rc.abs()
    }
}

/// get_event_name
fn event_name(e: u16) -> &'static str {
    ["archive", "restore", "cancel", "release", "remove", "state"].get(e as usize).copied().unwrap_or("unknown")
}

/// CLF_GET_BITS: hsm_get_cl_event, _flags, _error
pub fn hsm_event(f: u16) -> u16 {
    ((f as u32) >> 7 & 0x7) as u16
}
fn hsm_flags(f: u16) -> u16 {
    ((f as u32) >> 10 & 0x3) as u16
}
fn hsm_error(f: u16) -> i32 {
    (f & 0x7f) as i32
}
/// enum hsm_event: HE_STATE
const HE_STATE: u16 = 5;

/// CL_BASE_FORMAT
fn base(mdt: &[u8], r: &ClRec) -> Vec<u8> {
    let flag_buff = if r.type_ == CL_HSM && cfg!(feature = "lhsm") {
        format!("({}{},rc={})", event_name(hsm_event(r.flags)),
                if hsm_flags(r.flags) & CLF_HSM_DIRTY != 0 { ",dirty" } else { "" }, hsm_error(r.flags))
    } else {
        String::new()
    };
    cat!(mdt, format!(": {} {:02}{:<5} {}.{:09} 0x{:x}{} t={}", r.index, r.type_ as i32, type2str(r.type_),
        cltime2sec(r.time) as u32, cltime2nsec(r.time), r.flags & CLF_FLAGMASK, flag_buff, r.tfid.to_str()).as_bytes())
}

/// dump_record
fn dump_record(log: &LogState, level: i32, mdt: &[u8], r: &ClRec) {
    let mut s = base(mdt, r);
    if r.namelen != 0 {
        s.extend_from_slice(&cat!(format!(" p={} ", r.pfid.to_str()).as_bytes(), r.name_printed()));
    }
    if r.flags & CLF_RENAME != 0 && fid_is_sane(&r.sfid) {
        s.extend_from_slice(&cat!(format!(" s={} sp={} ", r.sfid.to_str(), r.spfid.to_str()).as_bytes(),
            lamplighter_config::cstr(r.sname())));
    }
    if r.flags & CLF_JOBID != 0 && !r.jobid.is_empty() {
        s.extend_from_slice(&cat!(b" J=", r.jobid));
    }
    // (RBH_PATH_MAX - 1)
    s.truncate(4095);
    logs::display(log, level, TAG, &s);
    logs::changelogs(log, &s);
}

/// The records a new one may make redundant (record_filters[])
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ignore {
    Never,
    Mask(u32),
    Cancel(u32),
    Always,
}

fn record_filter(t: u32) -> Ignore {
    let b = |t: u32| 1u32 << t;
    match t {
        CL_MARK => Ignore::Always,
        CL_TRUNC | CL_CLOSE => Ignore::Mask(b(CL_TRUNC) | b(CL_CLOSE) | b(CL_MTIME) | b(CL_CREATE)),
        CL_MTIME => Ignore::Mask(b(CL_TRUNC) | b(CL_CLOSE) | b(CL_MTIME) | b(CL_CREATE) | b(CL_MKNOD) | b(CL_MKDIR)),
        CL_CTIME | CL_SETATTR => Ignore::Mask(b(CL_CTIME) | b(CL_SETATTR) | b(CL_CREATE) | b(CL_MKNOD) | b(CL_MKDIR)),
        CL_UNLINK => Ignore::Cancel(b(CL_CREATE) | b(CL_MKNOD)),
        CL_RMDIR => Ignore::Cancel(b(CL_MKDIR)),
        _ => Ignore::Never,
    }
}

/// The reader thread's own state: its queue (op_queue, with the id hash
/// it is searched by) and the CL_RENAME waiting for its CL_EXT
struct Queue {
    ops: VecDeque<Op>,
    cl_rename: Option<ClRec>,
}

impl Queue {
    fn rec(op: &Op) -> &ClRec {
        &op.cl.as_ref().expect("a changelog operation").rec
    }

    /// The queued operations of this FID (get_hash_slot, the slot's list
    /// filtered on cr_tfid), newest first
    fn same_fid(&self, fid: &EntryId) -> Vec<usize> {
        (0..self.ops.len()).rev()
            .filter(|&i| self.ops[i].entry_id == Some(*fid) && Self::rec(&self.ops[i]).tfid == *fid)
            .collect()
    }
}

/// A reader thread (chglog_reader_thr) and what drives it
pub struct ReaderThread {
    pub reader: Arc<Reader>,
    hdlr: *mut c_void,
    flags: c_int,
    q: Queue,
}

// SAFETY: the changelog handle is used by one thread at a time: the reader
// that owns it, then the main thread (cl_reader_done) after the join
unsafe impl Send for ReaderThread {}

impl ReaderThread {
    fn display(&self, level: i32, msg: &[u8]) {
        self.reader.display(level, msg);
    }

    fn cfg(&self) -> MutexGuard<'_, ChglogConfig> {
        lock(&self.reader.cfg.cfg)
    }

    /// set_name: the parent and name from the record (not a MIGRT's)
    fn set_name(&self, op: &mut Op) {
        let rec = op.cl.as_ref().expect("a changelog operation").rec.clone();
        use lamplighter_config::attrs::{ATTR_INDEX_NAME, ATTR_INDEX_PARENT_ID, ATTR_INDEX_PATH_UPDATE};
        if rec.namelen == 0 || rec.type_ == CL_MIGRATE {
            op.fs_attrs.name.clear();
            return;
        }
        op.fs_attrs.mask.set_index(ATTR_INDEX_NAME);
        // rh_strncpy(name, cr_name, MIN(sizeof(name), namelen + 1))
        let n = (rec.namelen as usize).min(255);
        let mut name = rec.name().to_vec();
        name.truncate(n);
        op.fs_attrs.name = name;
        if fid_is_sane(&rec.pfid) {
            op.fs_attrs.mask.set_index(ATTR_INDEX_PARENT_ID);
            op.fs_attrs.parent_id = rec.pfid;
            op.fs_attrs.mask.set_index(ATTR_INDEX_PATH_UPDATE);
            op.fs_attrs.path_update = now() as u32;
        } else {
            self.display(LVL_MAJOR, format!("Error: insane parent fid {} in {} changelog record (namelen={})",
                rec.pfid.to_str(), type2str(rec.type_), rec.namelen).as_bytes());
        }
    }

    /// process_op_queue: push the oldest (or all) operations
    fn process_op_queue(&mut self, ep: &EntryProcessor, push_all: bool) {
        let (max_age, max_size) = {
            let c = self.cfg();
            (c.queue_max_age, c.queue_max_size)
        };
        let oldest = now() - max_age;
        self.display(LVL_FULL, b"processing changelog queue");
        while let Some(op) = self.q.ops.front() {
            let inserted = op.cl.as_ref().expect("a changelog operation").inserted;
            if !push_all && (self.q.ops.len() as u32) < max_size as u32 && inserted > oldest {
                break;
            }
            let mut op = self.q.ops.pop_front().expect("an operation");
            let rec = Queue::rec(&op).clone();
            self.display(LVL_FULL, format!("pushing cl record #{}: age={}", rec.index, now() - inserted).as_bytes());
            self.set_name(&mut op);
            ep.push(op, STAGE_GET_INFO_DB);
            let mut st = lock(&self.reader.stats);
            st.last_push.update(&rec);
            st.op_queue_count = self.q.ops.len() as u32;
        }
    }

    /// insert_into_hash: queue an operation for this record
    fn insert(&mut self, rec: ClRec, flags: u32) {
        let check_if_last_entry = rec.type_ == CL_UNLINK && rec.flags & CLF_UNLINK_LAST == 0;
        let get_fid_from_db = flags & GET_FID_FROM_DB != 0;
        let entry_id = if get_fid_from_db { None } else { Some(rec.tfid) };
        let cl = ClOp {
            rec,
            mdt: self.reader.mdt_name.clone(),
            reader: self.reader.clone(),
            check_if_last_entry,
            get_fid_from_db,
            inserted: now(),
        };
        let op = Op { entry_id, cl: Some(Box::new(cl)), ..Op::default() };
        self.q.ops.push_back(op);
        lock(&self.reader.stats).op_queue_count = self.q.ops.len() as u32;
    }

    /// Drop a queued operation (a record it made redundant)
    fn drop_queued(&mut self, i: usize) {
        self.q.ops.remove(i);
        let mut st = lock(&self.reader.stats);
        st.op_queue_count = self.q.ops.len() as u32;
        // removed record was previously counted as interesting
        st.interesting_records -= 1;
    }

    /// can_ignore_hsm_record: a new HSM record replaces a queued "state"
    /// one (and is never ignored)
    fn can_ignore_hsm_record(&mut self, rec: &ClRec) -> bool {
        let dev = self.reader.mdtdevice.clone();
        for i in self.q.same_fid(&rec.tfid) {
            let prev = Queue::rec(&self.q.ops[i]).clone();
            self.display(LVL_FULL, &cat!(b"    checking against previous HSM record ", base(&dev, &prev)));
            if hsm_event(prev.flags) == HE_STATE {
                self.display(LVL_FULL, &cat!(b"    removing previous HSM record ", base(&dev, &prev)));
                self.drop_queued(i);
                return false;
            }
        }
        false
    }

    /// can_ignore_record
    fn can_ignore_record(&mut self, rec: &mut ClRec) -> bool {
        if cfg!(feature = "lhsm") && rec.type_ == CL_HSM {
            return self.can_ignore_hsm_record(rec);
        }
        let dev = self.reader.mdtdevice.clone();
        let filter = record_filter(rec.type_);
        let mask = match filter {
            Ignore::Never => return false,
            Ignore::Always => {
                logs::changelogs(&self.reader.log, &cat!(b"(ignored redundant record ", dev,
                    format!(":{})", rec.index).as_bytes()));
                return true;
            }
            Ignore::Mask(m) | Ignore::Cancel(m) => m,
        };
        self.display(LVL_FULL, &cat!(b"Incoming record ", base(&dev, rec)));
        for i in self.q.same_fid(&rec.tfid) {
            let prev = Queue::rec(&self.q.ops[i]).clone();
            self.display(LVL_FULL, &cat!(b"    checking against previous record ", base(&dev, &prev)));
            if let Ignore::Cancel(_) = filter {
                if mask & (1 << prev.type_) == 0 {
                    self.display(LVL_FULL, b"-> Significant record between create/unlink sequence: peer must be kept");
                    return false;
                }
                self.display(LVL_FULL, b"-> Log peer to be cancelled");
                logs::changelogs(&self.reader.log, &cat!(b"(dropped log peer ", dev, format!(":{}; ", prev.index)
                    .as_bytes(), dev, format!(":{})", rec.index).as_bytes()));
                self.drop_queued(i);
                return true;
            }
            if mask & (1 << prev.type_) != 0 {
                self.display(LVL_FULL, b"-> Ignored");
                // acknowledging n acknowledges n+1 too: same entry
                if rec.index == prev.index + 1 {
                    self.display(LVL_FULL, format!("acknowledging {} will acknowledge {} too", prev.index, rec.index)
                        .as_bytes());
                    if let Some(c) = self.q.ops[i].cl.as_mut() {
                        c.rec.index += 1;
                    }
                }
                logs::changelogs(&self.reader.log, &cat!(b"(ignored redundant record ", dev,
                    format!(":{})", rec.index).as_bytes()));
                return true;
            }
        }
        false
    }

    /// cl_rename2unlink_flags
    fn rename2unlink_flags(&self, flags: u16, pipeline_flags: &mut u32) -> u16 {
        let c = self.cfg();
        let mut ret = 0;
        if c.mds_has_lu1331 {
            if flags & CLF_RENAME_LAST != 0 {
                ret |= CLF_UNLINK_LAST;
            }
            if flags & CLF_RENAME_LAST_EXISTS != 0 {
                ret |= CLF_UNLINK_HSM_EXISTS;
            }
        } else {
            *pipeline_flags |= CHECK_IF_LAST_ENTRY;
        }
        if !c.mds_has_lu543 {
            *pipeline_flags |= GET_FID_FROM_DB;
        }
        ret
    }

    /// create_fake_unlink_record: the target a rename removes. (C left the
    /// flags it returns uninitialised before adding to them, so such an
    /// unlink could carry any of the pipeline's flags; they start at 0.)
    fn fake_unlink(&self, rec_in: &ClRec, insert_flags: &mut u32) -> ClRec {
        *insert_flags = 0;
        let flags = self.rename2unlink_flags(rec_in.flags, insert_flags);
        *insert_flags |= PLR_FLG_FREE2;
        let name = rec_in.name().to_vec();
        let mut raw_name = name.clone();
        raw_name.push(0);
        let rec = ClRec {
            namelen: (name.len() + 1) as u16,
            flags,
            type_: CL_UNLINK,
            index: rec_in.index.wrapping_sub(1),
            raw_name,
            sfid: EntryId::default(),
            spfid: EntryId::default(),
            jobid: Vec::new(),
            ..rec_in.clone()
        };
        self.display(LVL_DEBUG, &cat!(format!("Unlink: object={}, name=", rec.tfid.to_str()).as_bytes(),
            rec.name(), format!(", flags={}", alt_hex(rec.flags as u64)).as_bytes()));
        rec
    }

    /// create_fake_rename_record: the source of a one-record rename
    fn fake_rename(&self, rec_in: &ClRec) -> ClRec {
        let sname = rec_in.sname().to_vec();
        let mut raw_name = sname.clone();
        raw_name.push(0);
        ClRec {
            flags: 0,
            namelen: (sname.len() + 1) as u16,
            raw_name,
            index: rec_in.index.wrapping_sub(1),
            tfid: rec_in.sfid,
            pfid: rec_in.spfid,
            sfid: EntryId::default(),
            spfid: EntryId::default(),
            jobid: Vec::new(),
            ..rec_in.clone()
        }
    }

    /// process_log_rec
    fn process_log_rec(&mut self, mut rec: ClRec) -> i32 {
        let dev = self.reader.mdtdevice.clone();
        dump_record(&self.reader.log, LVL_DEBUG, &dev, &rec);
        let opnum = rec.type_;
        if opnum < CL_LAST {
            lock(&self.reader.stats).cl_counters[opnum as usize] += 1;
        } else {
            self.display(LVL_CRIT, format!("Log record type {opnum} out of bounds.").as_bytes());
            return libc::EINVAL;
        }
        if self.can_ignore_record(&mut rec) {
            self.display(LVL_FULL, format!("Ignoring event {}", type2str(opnum)).as_bytes());
            lock(&self.reader.stats).suppressed_records += 1;
            return 0;
        }
        lock(&self.reader.stats).interesting_records += 1;
        if rec.type_ == CL_RENAME {
            if self.q.cl_rename.is_some() {
                self.display(LVL_CRIT, b"Got 2 CL_RENAME in a row without a CL_EXT.");
                dump_record(&self.reader.log, LVL_CRIT, &dev, &rec);
                self.dump_op_queue(LVL_CRIT, 32);
                self.q.cl_rename = None;
            }
            if rec.flags & CLF_RENAME != 0 {
                // one record per rename: the MDS has LU-543 and LU-1331
                {
                    let mut c = self.cfg();
                    if !c.mds_has_lu543 || !c.mds_has_lu1331 {
                        drop(c);
                        self.display(LVL_EVENT, b"LU-1331 is fixed in this version of Lustre.");
                        c = self.cfg();
                        c.mds_has_lu543 = true;
                        c.mds_has_lu1331 = true;
                    }
                }
                if !fid_is_zero(&rec.tfid) {
                    let mut f = 0;
                    let unlink = self.fake_unlink(&rec, &mut f);
                    self.insert(unlink, f);
                }
                self.display(LVL_DEBUG, &cat!(format!("Rename: object={}, old parent/name={}/", rec.sfid.to_str(),
                    rec.spfid.to_str()).as_bytes(), lamplighter_config::cstr(rec.sname()),
                    format!(", new parent/name={}/", rec.pfid.to_str()).as_bytes(), rec.name()));
                // as older Lustre: RNMFRM removes the old name, RNMTO adds
                // the new one
                let from = self.fake_rename(&rec);
                self.insert(from, PLR_FLG_FREE2);
                rec.type_ = CL_EXT;
                rec.tfid = rec.sfid;
                self.insert(rec, 0);
            } else {
                // followed by a CL_EXT: kept until then
                self.q.cl_rename = Some(rec);
            }
        } else if rec.type_ == CL_EXT {
            let Some(ren) = self.q.cl_rename.take() else {
                self.display(LVL_CRIT, b"Got CL_EXT without a CL_RENAME.");
                dump_record(&self.reader.log, LVL_CRIT, &dev, &rec);
                self.dump_op_queue(LVL_CRIT, 32);
                return 0;
            };
            {
                let mut c = self.cfg();
                if !c.mds_has_lu543 && (fid_is_zero(&rec.tfid) || ren.tfid != rec.tfid) {
                    c.mds_has_lu543 = true;
                    drop(c);
                    self.display(LVL_EVENT, b"LU-543 is fixed in this version of Lustre.");
                }
            }
            if !fid_is_zero(&rec.tfid) {
                let mut f = 0;
                let unlink = self.fake_unlink(&rec, &mut f);
                self.insert(unlink, f);
            }
            rec.tfid = ren.tfid;
            self.insert(ren, 0);
            self.insert(rec, 0);
        } else {
            self.insert(rec, 0);
        }
        0
    }

    /// dump_op_queue: the `num` most recent queued records (-1: all)
    fn dump_op_queue(&self, level: i32, mut num: i32) {
        if self.reader.log.debug_level() < level || num == 0 {
            return;
        }
        for op in self.q.ops.iter().rev() {
            dump_record(&self.reader.log, level, &self.reader.mdtdevice, Queue::rec(op));
            if num != -1 {
                num -= 1;
                if num == 0 {
                    return;
                }
            }
        }
    }

    /// cl_get_one: Ok(record), Err(true) to go on, Err(false) to stop
    fn get_one(&mut self) -> Result<ClRec, bool> {
        let mut p: *mut u8 = std::ptr::null_mut();
        // SAFETY: an open handle; the record is copied, then freed
        let rc = unsafe { llapi_changelog_recv(self.hdlr, &mut p) };
        let log = self.reader.log.clone();
        if rc != 0 && rc != 1 {
            let last = lock(&self.reader.stats).last_read.rec_id;
            logs::changelogs(&log, format!(">>> llapi_changelog_recv returned error {rc} (last record = {last})")
                .as_bytes());
            logs::flush_all();
        }
        match rc {
            0 => {
                // SAFETY: a record from llapi_changelog_recv
                let rec = unsafe { ClRec::from_raw(p) };
                // SAFETY: the same record
                unsafe { llapi_changelog_free(&mut p) };
                let mut st = lock(&self.reader.stats);
                st.last_read.update(&rec);
                st.nb_read += 1;
                Ok(rec)
            }
            x if x == -libc::EINTR => {
                self.display(LVL_EVENT, b"llapi_changelog_recv() interrupted. Retrying.");
                Err(true)
            }
            _ => {
                if rc != 1 {
                    self.display(LVL_EVENT, format!("Error {rc} in llapi_changelog_recv(): {}. Trying to reopen it.",
                        crate::strerror(-rc)).as_bytes());
                }
                if self.reader.cfg.one_shot {
                    return Err(false);
                }
                let mut h = self.hdlr;
                self.reader.log_close(&mut h);
                self.hdlr = h;
                let (polling, interval) = {
                    let c = self.cfg();
                    (c.force_polling, c.polling_interval)
                };
                let dev = String::from_utf8_lossy(&self.reader.mdtdevice).into_owned();
                if polling {
                    self.display(LVL_FULL, format!("EOF reached on changelog from {dev}, reopening in {interval} sec")
                        .as_bytes());
                    rh_sleep(interval);
                } else {
                    self.display(LVL_EVENT, b"WARNING: EOF reached on ChangeLog whereas FOLLOW flag was specified. \
                        Re-opening in 1 sec...");
                    rh_sleep(1);
                }
                let start = {
                    let mut st = lock(&self.reader.stats);
                    st.nb_reopen += 1;
                    st.last_read.rec_id + 1
                };
                // SAFETY: C strings, a handle slot
                let rc = unsafe { llapi_changelog_start(&mut self.hdlr, self.flags,
                    cs(&self.reader.mdtdevice).as_ptr(), start as i64) };
                if rc != 0 {
                    rh_sleep(1);
                    self.display(LVL_EVENT, format!("Error reopening changelog will try again soon: {rc} - {}",
                        crate::strerror(-rc)).as_bytes());
                }
                Err(true)
            }
        }
    }

    /// chglog_reader_thr
    pub fn run(mut self, ep: &EntryProcessor) -> Self {
        let interval = self.cfg().queue_check_interval;
        let mut next_push_time = now() + interval;
        while !self.reader.force_stop.load(Ordering::SeqCst) {
            let (max_size, check) = {
                let c = self.cfg();
                (c.queue_max_size, c.queue_check_interval)
            };
            if self.q.ops.len() as u32 >= max_size as u32 || next_push_time <= now() {
                self.process_op_queue(ep, false);
                next_push_time = now() + check;
                if logs::has_changelogs_file() {
                    logs::flush_all();
                }
            }
            match self.get_one() {
                Ok(rec) => {
                    self.process_log_rec(rec);
                }
                Err(true) => continue,
                Err(false) => break,
            }
        }
        // one shot: all pending records are processed; else (a signal)
        // they are dropped
        if self.reader.cfg.one_shot {
            self.process_op_queue(ep, true);
        }
        self.display(LVL_CRIT, b"Changelog reader thread terminating");
        logs::flush_all();
        self
    }

    /// cl_reader_done, for this reader: clear what is still batched,
    /// close the changelog
    pub fn done(&mut self) {
        {
            let mut st = lock(&self.reader.stats);
            self.reader.clear_records(&mut st);
        }
        let mut h = self.hdlr;
        self.reader.log_close(&mut h);
        self.hdlr = h;
    }
}

/// rh_sleep: whole seconds, the daemon's signals interrupting nothing
fn rh_sleep(secs: i64) {
    if secs > 0 {
        std::thread::sleep(std::time::Duration::from_secs(secs as u64));
    }
}

/// max_count_to_hash_size is irrelevant here: the queue is searched by
/// FID directly
/// cl_reader_start: one reader per MDT (or the one `mdt_index` names)
#[allow(clippy::too_many_arguments)]
pub fn start(log: &LogState, mut cfg: ChglogConfig, one_shot: bool, mdt_index: i32, fsname: &[u8],
             lmgr_cfg: &lamplighter_config::modules::LmgrConfig, dne: bool)
    -> Result<(Arc<Shared>, Vec<ReaderThread>), i32> {
    for (i, m) in cfg.mdt_def.iter().enumerate() {
        if mdt_index == -1 || mdt_index == i as i32 {
            logs::display(log, LVL_FULL, TAG, &cat!(format!("mdt[{i}] = ").as_bytes(), m.mdt_name));
        }
    }
    if cfg.mdt_def.is_empty() {
        logs::display(log, LVL_CRIT, TAG, b"ERROR: no MDT ChangeLog has been defined in configuration");
        return Err(libc::EINVAL);
    } else if !dne && (cfg.mdt_def.len() > 1 || mdt_index > 0) {
        logs::display(log, LVL_CRIT, TAG, b"ERROR: multiple MDTs are not supported with this version of Lustre");
        return Err(libc::ENOTSUP);
    } else if mdt_index >= cfg.mdt_def.len() as i32 {
        logs::display(log, LVL_CRIT, TAG, format!("The specified mdt_index ({mdt_index}) exceeds the MDT count in \
            configuration file ({})", cfg.mdt_def.len()).as_bytes());
        return Err(libc::EINVAL);
    }
    if mdt_index != -1 {
        let keep = cfg.mdt_def[mdt_index as usize].clone();
        cfg.mdt_def = vec![keep];
        logs::display(log, LVL_MAJOR, TAG, &cat!(b"Starting changelog reader only for ", cfg.mdt_def[0].mdt_name,
            b", as specified by command line"));
    }
    let force_polling = cfg.force_polling;
    let defs = cfg.mdt_def.clone();
    let shared = Arc::new(Shared { cfg: Mutex::new(cfg), one_shot });
    // a connection to get the last committed record (none: from the start;
    // C kept it open when it failed further on: it is closed here)
    let mut lmgr = Lmgr::init_access(lmgr_cfg, log).ok();
    let mut out = Vec::new();
    for (i, d) in defs.iter().enumerate() {
        let mdtdevice = cat!(fsname, b"-", d.mdt_name);
        let mdtdevice = mdtdevice[..mdtdevice.len().min(127)].to_vec();
        let reader = Arc::new(Reader {
            thr_index: i,
            mdtdevice: mdtdevice.clone(),
            mdt_name: d.mdt_name.clone(),
            reader_id: d.reader_id.clone(),
            force_stop: AtomicBool::new(false),
            stats: Mutex::new(Stats { last_report: now(), ..Stats::default() }),
            log: log.clone(),
            cfg: shared.clone(),
        });
        let flags = (if one_shot || force_polling { 0 } else { CHANGELOG_FLAG_FOLLOW }) | CHANGELOG_FLAG_BLOCK
            | CHANGELOG_FLAG_JOBID;
        let mut last_rec = 0u64;
        if let Some(l) = lmgr.as_mut() {
            last_rec = reader.retrieve_last_commit(l);
            if last_rec != 0 {
                last_rec += 1;
            }
        }
        logs::display(log, LVL_DEBUG, TAG, &cat!(b"Opening chglog for ", mdtdevice, format!(" (start_rec={last_rec})")
            .as_bytes()));
        let mut hdlr: *mut c_void = std::ptr::null_mut();
        // SAFETY: C strings, a handle slot
        let rc = unsafe { llapi_changelog_start(&mut hdlr, flags, cs(&mdtdevice).as_ptr(), last_rec as i64) };
        if rc != 0 {
            logs::display(log, LVL_CRIT, TAG, &cat!(format!("ERROR {rc} opening changelog for MDT '").as_bytes(),
                mdtdevice, format!("': {}", crate::strerror(rc.abs())).as_bytes()));
            return Err(rc.abs());
        }
        out.push(ReaderThread { reader, hdlr, flags, q: Queue { ops: VecDeque::new(), cl_rename: None } });
    }
    Ok((shared, out))
}

/// show_rec_stats
fn show_rec_stats(log: &LogState, verb: &str, verb_ed: &str, rs: &mut RecStats, last_report: i64) {
    if rs.rec_id == 0 {
        return;
    }
    let fmt = |sec: i64| {
        let t = sec as libc::time_t;
        // SAFETY: localtime_r into our own struct, strftime into our buffer
        unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            libc::localtime_r(&t, &mut tm);
            let mut buf = [0u8; 256];
            let f = CString::new("%Y/%m/%d %T").expect("no NUL");
            let n = libc::strftime(buf.as_mut_ptr() as *mut c_char, buf.len(), f.as_ptr(), &tm);
            String::from_utf8_lossy(&buf[..n]).into_owned()
        }
    };
    let t = now();
    logs::display(log, LVL_MAJOR, "STATS", format!("   last {verb_ed}: rec_id={}, rec_time={}.{:06}, {verb_ed} at \
        {}.{:06}", rs.rec_id, fmt(rs.rec_time.sec), rs.rec_time.usec as u64, fmt(rs.step_time.sec),
        rs.step_time.usec as u64).as_bytes());
    if rs.last_report_rec_id != 0 && t > last_report {
        let interval = (t - last_report) as f64;
        let speed = rs.rec_id.wrapping_sub(rs.last_report_rec_id) as f64 / interval;
        let ratio = ((rs.rec_time.sec as f64 + rs.rec_time.usec as f64 * 0.000001)
            - (rs.last_report_rec_time.sec as f64 + rs.last_report_rec_time.usec as f64 * 0.000001)) / interval;
        logs::display(log, LVL_MAJOR, "STATS", format!("       {verb} speed: {speed:.2} rec/sec, log/real time \
            ratio: {ratio:.2}").as_bytes());
    }
    rs.last_report_rec_id = rs.rec_id;
    rs.last_report_rec_time = rs.rec_time;
}

/// cl_reader_dump_stats
pub fn dump_stats(log: &LogState, readers: &[Arc<Reader>], fsname: &[u8]) {
    for (i, r) in readers.iter().enumerate() {
        let polling_interval = lock(&r.cfg.cfg).polling_interval;
        let mut st = lock(&r.stats);
        let s = |m: Vec<u8>| logs::display(log, LVL_MAJOR, "STATS", &m);
        s(format!("ChangeLog reader #{i}:").into_bytes());
        s(cat!(b"   fs_name    =   ", fsname));
        s(cat!(b"   mdt_name   =   ", r.mdt_name));
        s(cat!(b"   reader_id  =   ", r.reader_id));
        s(format!("   records read        = {}", st.nb_read).into_bytes());
        s(format!("   interesting records = {}", st.interesting_records).into_bytes());
        s(format!("   suppressed records  = {}", st.suppressed_records).into_bytes());
        s(format!("   records pending     = {}", st.op_queue_count).into_bytes());
        if r.force_stop.load(Ordering::SeqCst) {
            s(b"   status              = terminating".to_vec());
        } else if st.nb_reopen == st.last_reopen {
            s(b"   status              = busy".to_vec());
        } else if now() - st.last_report == (st.nb_reopen - st.last_reopen) as i64 * polling_interval {
            if st.last_read.rec_id.wrapping_sub(st.last_read.last_report_rec_id) > 1 {
                s(b"   status              = almost idle".to_vec());
            } else {
                s(b"   status              = idle".to_vec());
            }
        }
        if st.nb_read > 0 {
            let lr = st.last_report;
            show_rec_stats(log, "receive", "received", &mut st.last_read, lr);
            show_rec_stats(log, "push", "pushed", &mut st.last_push, lr);
            show_rec_stats(log, "commit", "committed", &mut st.last_commit, lr);
            show_rec_stats(log, "clear", "cleared", &mut st.last_clear, lr);
        }
        s(b"   ChangeLog stats:".to_vec());
        let mut buf = String::new();
        for j in 0..CL_LAST as usize {
            if buf.len() >= 80 {
                s(format!("   {buf}").into_bytes());
                buf.clear();
            }
            if !buf.is_empty() {
                buf.push_str(", ");
            }
            buf.push_str(&format!("{}: {}", type2str(j as u32), st.cl_counters[j]));
        }
        if !buf.is_empty() {
            s(format!("   {buf}").into_bytes());
        }
    }
}

/// store_thread_info
fn store_thread_info(lmgr: &mut Lmgr, r: &Reader) {
    let mdt = String::from_utf8_lossy(&r.mdt_name).into_owned();
    let mut st = lock(&r.stats);
    let (lr, lp, lc) = (st.last_read, st.last_push, st.last_clear);
    r.store_rec_stats(lmgr, CL_LAST_READ_REC, &lr);
    r.store_rec_stats(lmgr, CL_LAST_PUSHED_REC, &lp);
    r.store_rec_stats(lmgr, CL_LAST_CLEARED_REC, &lc);
    for i in 0..CL_LAST as usize {
        let var = format!("{CL_COUNT_PREFIX}_{mdt}_{}", type2str(i as u32));
        let last = match lmgr.get_var(&var) {
            Ok(v) => str2bigint(&v[..v.len().min(255)]) as u64,
            Err(_) => 0,
        };
        let current = st.cl_counters[i];
        let diff = current.wrapping_sub(st.cl_reported[i]);
        if lmgr.set_var(&var, last.wrapping_add(diff).to_string().as_bytes()).is_ok() {
            st.cl_reported[i] = current;
        }
        let _ = lmgr.set_var(&format!("{CL_DIFF_PREFIX}_{mdt}_{}", type2str(i as u32)), diff.to_string().as_bytes());
    }
    let _ = lmgr.set_var(&format!("{CL_DIFF_INTERVAL}_{mdt}"), ((now() - st.last_report) as u64).to_string().as_bytes());
    st.last_report = now();
    st.last_reopen = st.nb_reopen;
}

/// cl_reader_store_stats
pub fn store_stats(lmgr: &mut Lmgr, readers: &[Arc<Reader>]) {
    for r in readers {
        store_thread_info(lmgr, r);
    }
}

/// printf's "%#x": "0" for zero, 0x... otherwise
pub(crate) fn alt_hex(v: u64) -> String {
    if v == 0 { "0".into() } else { format!("{v:#x}") }
}
