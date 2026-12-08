// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/list_mgr/listmgr_init.c
// (ListMgr_InitAccess), listmgr_vars.c, listmgr_common.c (delayed retries)
// and src/common/rbh_misc.c (CheckLastFS) (Copyright (C) CEA/DAM,
// CeCILL-C).

//! A list manager session (lmgr_t): a connection in READ COMMITTED
//! isolation, the retry state for retryable database errors, and the
//! VARS table.

use std::time::Instant;

use lamplighter_config::cat;
use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_DEBUG, LVL_EVENT, LVL_FULL};
use lamplighter_config::modules::{GlobalConfig, LmgrConfig};

use crate::fsinfo::FsInfo;
use crate::mysql::Conn;
use crate::rc::*;
use crate::LISTMGR_TAG;

/// A list manager session (lmgr_t).
pub struct Lmgr {
    pub conn: Conn,
    retry_delay: i64,
    retry_count: u32,
    first_error: Option<Instant>,
    last_err: (&'static str, u32),
    retry_min: i64,
    retry_max: i64,
    /// lmgr_config.commit_behavior: 0 autocommit, 1 transactions, n > 1
    /// a commit every n operations
    pub commit_behavior: u32,
    /// operations since the last commit (periodic commits)
    pub last_commit: u32,
    pub force_commit: bool,
    /// nbop[]: successful gets, inserts, updates and removals (the
    /// pipeline's statistics)
    pub nbop: [u32; 4],
    /// the last delayed_retry gave up because of CANCEL_RETRY (C's
    /// retry_status 2)
    pub cancelled: bool,
}

/// lmgr_cancel_retry: set by a termination signal, so that operations
/// stop retrying after a retryable error
pub static CANCEL_RETRY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// nbop indexes
pub const OPIDX_GET: usize = 0;
pub const OPIDX_INSERT: usize = 1;
pub const OPIDX_UPDATE: usize = 2;
pub const OPIDX_RM: usize = 3;

/// db_is_retryable
pub fn is_retryable(rc: i32) -> bool {
    matches!(rc, DB_CONNECT_FAILED | DB_DEADLOCK)
}

impl Lmgr {
    /// ListMgr_InitAccess
    pub fn init_access(cfg: &LmgrConfig, log: &LogState) -> Result<Lmgr, i32> {
        let mut conn = Conn::connect(cfg, log)?;
        if let Err(rc) = conn.exec(b"SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED", false, false) {
            logs::display(log, LVL_CRIT, LISTMGR_TAG,
                &cat!(b"Failed to set READ_COMMITTED isolation level: Error: ", conn.error()));
            return Err(rc);
        }
        Ok(Lmgr {
            conn,
            retry_delay: 0,
            retry_count: 0,
            first_error: None,
            last_err: ("", 0),
            retry_min: cfg.connect_retry_min,
            retry_max: cfg.connect_retry_max,
            commit_behavior: cfg.commit_behavior,
            last_commit: 0,
            force_commit: false,
            nbop: [0; 4],
            cancelled: false,
        })
    }

    /// _lmgr_delayed_retry: whether to restart the operation. `func` and
    /// `line` are the C caller's, as its messages name them.
    pub fn delayed_retry(&mut self, rc: i32, func: &'static str, line: u32) -> bool {
        let log = self.conn.log.clone();
        if !is_retryable(rc) {
            if self.retry_delay != 0 {
                if self.last_err == (func, line) && rc == DB_SUCCESS {
                    let d = self.first_error.map(|t| t.elapsed()).unwrap_or_default();
                    logs::display(&log, LVL_EVENT, LISTMGR_TAG, format!("DB operation succeeded after {} retries ({}.{:03} sec)",
                        self.retry_count, d.as_secs(), d.subsec_millis()).as_bytes());
                }
                self.retry_delay = 0;
                self.retry_count = 0;
                self.first_error = None;
            }
            return false;
        }
        // got a termination signal: stop transactions and exit
        if CANCEL_RETRY.load(std::sync::atomic::Ordering::Relaxed) {
            self.cancelled = true;
            return false;
        }
        if self.retry_delay == 0 {
            self.first_error = Some(Instant::now());
            // (lmgr_config: a reload changes the intervals)
            self.retry_delay = lamplighter_config::reload::setting::connect_retry_min(self.retry_min);
        } else {
            self.retry_delay = (self.retry_delay * 2).min(lamplighter_config::reload::setting::connect_retry_max(self.retry_max));
        }
        self.last_err = (func, line);
        if self.retry_count == 0 {
            logs::display(&log, LVL_EVENT, LISTMGR_TAG,
                format!("Retryable DB error in {func} l.{line}. Retrying...").as_bytes());
        } else {
            logs::display(&log, LVL_DEBUG, LISTMGR_TAG,
                format!("Retryable DB error in {func} l.{line}. Restarting transaction in {} sec...", self.retry_delay)
                    .as_bytes());
        }
        std::thread::sleep(std::time::Duration::from_secs(self.retry_delay.max(0) as u64));
        self.retry_count += 1;
        true
    }

    /// ListMgr_GetVar
    pub fn get_var(&mut self, name: &str) -> Result<Vec<u8>, i32> {
        loop {
            let r = get_var(&mut self.conn, name);
            let rc = r.as_ref().err().copied().unwrap_or(DB_SUCCESS);
            if !self.delayed_retry(rc, "ListMgr_GetVar", 117) {
                return r;
            }
        }
    }

    /// ListMgr_SetVar(name, NULL)
    pub fn del_var(&mut self, name: &str) -> Result<(), i32> {
        loop {
            let r = del_var(&mut self.conn, name);
            let rc = r.err().unwrap_or(DB_SUCCESS);
            if !self.delayed_retry(rc, "ListMgr_SetVar", 132) {
                return r;
            }
        }
    }

    /// ListMgr_SetVar
    pub fn set_var(&mut self, name: &str, value: &[u8]) -> Result<(), i32> {
        loop {
            let r = set_var(&mut self.conn, name, value);
            let rc = r.err().unwrap_or(DB_SUCCESS);
            if !self.delayed_retry(rc, "ListMgr_SetVar", 132) {
                return r;
            }
        }
    }
}

/// The variables a scan records in VARS (list_mgr.h)
pub mod vars {
    pub const USAGE_MAX: &str = "MaxUsage";
    pub const SCAN_INTERVAL: &str = "ScanInterval";
    pub const LAST_SCAN_START_TIME: &str = "LastScanStartTime";
    pub const LAST_SCAN_END_TIME: &str = "LastScanEndTime";
    pub const LAST_SCAN_PROCESSING_END_TIME: &str = "LastScanProcessingEndTime";
    pub const LAST_SCAN_STATUS: &str = "LastScanStatus";
    pub const LAST_SCAN_LAST_ACTION_TIME: &str = "LastScanLastActionTime";
    pub const LAST_SCAN_ENTRIES_SCANNED: &str = "LastScanEntriesScanned";
    pub const LAST_SCAN_ERRORS: &str = "LastScanErrors";
    pub const LAST_SCAN_TIMEOUTS: &str = "LastScanTimeouts";
    pub const LAST_SCAN_AVGMSPE: &str = "LastScanAvgMsPerEntry";
    pub const LAST_SCAN_CURMSPE: &str = "LastScanCurMsPerEntry";
    pub const LAST_SCAN_NB_THREADS: &str = "LastScanNbThreads";
    pub const PREV_SCAN_START_TIME: &str = "PrevScanStartTime";
    pub const PREV_SCAN_END_TIME: &str = "PrevScanEndTime";
    /// LastScanStatus values
    pub const SCAN_STATUS_DONE: &str = "done";
    pub const SCAN_STATUS_RUNNING: &str = "running";
    pub const SCAN_STATUS_ABORTED: &str = "aborted";
    pub const SCAN_STATUS_INCOMPLETE: &str = "incomplete";
    pub const SCAN_STATUS_PARTIAL: &str = "partial";
}

/// lmgr_set_var(NULL): delete a variable
pub fn del_var(conn: &mut Conn, name: &str) -> Result<(), i32> {
    let q = format!("DELETE FROM VARS WHERE varname ='{name}'");
    conn.exec(q.as_bytes(), false, false).map(|_| ())
}

/// The most a variable holds: VARS.value is a TEXT column
pub const VAR_VALUE_MAX: usize = 65535;

/// lmgr_get_var: the value, whatever its length. (C read it into a
/// 1024-byte buffer: a longer value was DB_BUFFER_TOO_SMALL. Fixed.)
pub fn get_var(conn: &mut Conn, name: &str) -> Result<Vec<u8>, i32> {
    let q = format!("SELECT value FROM VARS WHERE varname='{name}'");
    let log = conn.log.clone();
    let mut res = conn.exec(q.as_bytes(), true, false)?.expect("a result");
    match res.next_record(&log, 1)? {
        None => Err(DB_NOT_EXISTS),
        Some(row) => match row.into_iter().next().flatten() {
            None => Err(DB_REQUEST_FAILED),
            Some(v) => Ok(lamplighter_config::cstr(&v).to_vec()),
        },
    }
}

/// lmgr_set_var: up to VAR_VALUE_MAX bytes, DB_BUFFER_TOO_SMALL beyond.
/// (C escaped the value into a 1024-byte buffer: at most 511 bytes, so a
/// filesystem path longer than that could not be recorded. Fixed.)
pub fn set_var(conn: &mut Conn, name: &str, value: &[u8]) -> Result<(), i32> {
    let value = lamplighter_config::cstr(value);
    if value.len() > VAR_VALUE_MAX {
        return Err(DB_BUFFER_TOO_SMALL);
    }
    let e = conn.escape(value);
    let q = cat!(format!("INSERT INTO VARS (varname,value) VALUES ('{name}','"), e,
        b"') ON DUPLICATE KEY UPDATE value='", e, b"'");
    conn.exec(&q, false, false).map(|_| ())
}

/// CheckLastFS: the filesystem path and root id recorded in VARS must be
/// this configuration's; they are recorded when missing.
pub fn check_last_fs(cfg: &LmgrConfig, g: &GlobalConfig, fs: &FsInfo, log: &LogState) -> i32 {
    const TAG: &str = "CheckFS";
    let mut lmgr = match Lmgr::init_access(cfg, log) {
        Ok(l) => l,
        Err(rc) => {
            logs::display(log, LVL_CRIT, TAG, format!("Error {rc} connecting to database").as_bytes());
            return rc;
        }
    };
    let ro_hint = |rc: i32| if rc == DB_NOT_EXISTS {
        " (likely: database schema is not created yet, and you have a read-only DB access)."
    } else {
        ""
    };
    let mut rc = match lmgr.get_var("FS_Path") {
        Ok(v) => {
            if v != g.fs_path {
                logs::display(log, LVL_CRIT, TAG, &cat!(b"Filesystem ", g.fs_path,
                    b" does not correspond to database content (", v, b")"));
                logs::display(log, LVL_CRIT, TAG, b"Drop the database and restart the daemon.");
                -1
            } else {
                logs::display(log, LVL_DEBUG, TAG, &cat!(g.fs_path, b" matches database content."));
                0
            }
        }
        Err(DB_NOT_EXISTS) => {
            logs::display(log, LVL_FULL, TAG, &cat!(b"FS_Path='", g.fs_path, b"'."));
            match lmgr.set_var("FS_Path", &g.fs_path) {
                Ok(()) => 0,
                Err(rc) => {
                    logs::display(log, LVL_CRIT, TAG,
                        format!("Error {rc} setting variable 'FS_path'{}", ro_hint(rc)).as_bytes());
                    rc
                }
            }
        }
        Err(rc) => {
            logs::display(log, LVL_CRIT, TAG, format!("Error {rc} retrieving variable 'FS_path'").as_bytes());
            rc
        }
    };
    if fs.fs_key != 0 {
        let str_id = fs.root_id.nobrace();
        rc = match lmgr.get_var("RootId") {
            Ok(v) => {
                if v != str_id.as_bytes() {
                    logs::display(log, LVL_CRIT, TAG, &cat!(b"Root id changed! Previous value: '", v,
                        format!("', new value: '{str_id}'")));
                    logs::display(log, LVL_CRIT, TAG, b"Drop the database and restart the daemon.");
                    -1
                } else {
                    logs::display(log, LVL_DEBUG, TAG, format!("Root id '{str_id}' matches previous value.").as_bytes());
                    0
                }
            }
            Err(DB_NOT_EXISTS) => {
                logs::display(log, LVL_FULL, TAG, format!("RootId='{str_id}'.").as_bytes());
                match lmgr.set_var("RootId", str_id.as_bytes()) {
                    Ok(()) => 0,
                    Err(rc) => {
                        logs::display(log, LVL_CRIT, TAG,
                            format!("Error {rc} setting variable 'RootId'{}", ro_hint(rc)).as_bytes());
                        rc
                    }
                }
            }
            Err(rc) => {
                logs::display(log, LVL_CRIT, TAG, format!("Error {rc} retrieving variable 'RootId'").as_bytes());
                rc
            }
        };
    }
    // ListMgr_CloseAccess: nothing to commit in a read-only session
    drop(lmgr);
    rc
}
