// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/list_mgr/mysql_wrapper.c
// (Copyright (C) CEA/DAM, CeCILL-C).

//! The MariaDB access of the list manager, on libmariadb (MariaDB
//! Connector/C), as mysql_wrapper.c does it: the same calls, retries,
//! error conversions and log messages. The binding covers only the
//! functions the C wrapper uses (decided 2026-11-30, doc/RUST-PLAN.md).

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_uint, c_ulong, c_ulonglong, c_void};

use lamplighter_config::cat;
use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_DEBUG, LVL_EVENT, LVL_FULL, LVL_MAJOR};
use lamplighter_config::modules::LmgrConfig;

use crate::rc::*;
use crate::LISTMGR_TAG;

#[allow(non_camel_case_types)]
type MYSQL = c_void;
#[allow(non_camel_case_types)]
type MYSQL_RES = c_void;

/// enum mysql_option: MYSQL_OPT_RECONNECT (mysql.h, Connector/C 3.x)
const MYSQL_OPT_RECONNECT: c_int = 20;

#[link(name = "mariadb")]
extern "C" {
    fn mysql_init(mysql: *mut MYSQL) -> *mut MYSQL;
    fn mysql_options(mysql: *mut MYSQL, option: c_int, arg: *const c_void) -> c_int;
    fn mysql_real_connect(mysql: *mut MYSQL, host: *const c_char, user: *const c_char, passwd: *const c_char,
                          db: *const c_char, port: c_uint, unix_socket: *const c_char, flags: c_ulong) -> *mut MYSQL;
    fn mysql_close(mysql: *mut MYSQL);
    fn mysql_errno(mysql: *mut MYSQL) -> c_uint;
    fn mysql_error(mysql: *mut MYSQL) -> *const c_char;
    fn mysql_real_query(mysql: *mut MYSQL, q: *const c_char, length: c_ulong) -> c_int;
    fn mysql_store_result(mysql: *mut MYSQL) -> *mut MYSQL_RES;
    fn mysql_free_result(result: *mut MYSQL_RES);
    fn mysql_fetch_row(result: *mut MYSQL_RES) -> *mut *mut c_char;
    fn mysql_fetch_lengths(result: *mut MYSQL_RES) -> *mut c_ulong;
    fn mysql_num_fields(result: *mut MYSQL_RES) -> c_uint;
    fn mysql_num_rows(result: *mut MYSQL_RES) -> c_ulonglong;
    fn mysql_real_escape_string(mysql: *mut MYSQL, to: *mut c_char, from: *const c_char, length: c_ulong) -> c_ulong;
    fn mysql_get_server_version(mysql: *mut MYSQL) -> c_ulong;
    fn mysql_insert_id(mysql: *mut MYSQL) -> c_ulonglong;
}

// server and client error codes (mysqld_error.h, errmsg.h)
const ER_NO_SUCH_TABLE: u32 = 1146;
const ER_DUP_ENTRY: u32 = 1062;
const ER_TRG_DOES_NOT_EXIST: u32 = 1360;
const ER_BAD_FIELD_ERROR: u32 = 1054;
const ER_PARSE_ERROR: u32 = 1064;
const ER_LOCK_DEADLOCK: u32 = 1213;
const ER_LOCK_WAIT_TIMEOUT: u32 = 1205;
const ER_UNKNOWN_STMT_HANDLER: u32 = 1243;
const ER_UNKNOWN_ERROR: u32 = 1105;
const ER_QUERY_INTERRUPTED: u32 = 1317;
const ER_SERVER_SHUTDOWN: u32 = 1053;
const CR_COMMANDS_OUT_OF_SYNC: u32 = 2014;
const CR_CONNECTION_ERROR: u32 = 2002;
const CR_SERVER_GONE_ERROR: u32 = 2006;
const CR_SERVER_LOST: u32 = 2013;
const CR_CONN_HOST_ERROR: u32 = 2003;

/// A C string for libmariadb (the C code passes NUL-terminated buffers).
fn cs(s: &[u8]) -> CString {
    CString::new(lamplighter_config::cstr(s)).expect("no NUL")
}

/// A connection (db_conn_t).
pub struct Conn {
    ptr: *mut MYSQL,
    /// how log lines print (the tool's log configuration)
    pub log: LogState,
    /// the engine, for the lock timeout advice
    engine: Vec<u8>,
    /// the database name, for INFORMATION_SCHEMA queries
    pub db: Vec<u8>,
}

/// A stored query result (MYSQL_RES).
pub struct ResultSet {
    ptr: *mut MYSQL_RES,
}

/// A row: each field, or None for SQL NULL.
pub type Row = Vec<Option<Vec<u8>>>;

impl Drop for Conn {
    fn drop(&mut self) {
        // SAFETY: ptr came from mysql_init and is closed once.
        unsafe { mysql_close(self.ptr) };
        logs::display(&self.log, LVL_FULL, LISTMGR_TAG, b"Database connection closed");
    }
}

impl Drop for ResultSet {
    fn drop(&mut self) {
        // SAFETY: ptr came from mysql_store_result.
        unsafe { mysql_free_result(self.ptr) };
    }
}

impl ResultSet {
    /// db_next_record: the next row (at most `max` fields), None at the end.
    pub fn next_record(&mut self, log: &LogState, max: usize) -> Result<Option<Row>, i32> {
        // SAFETY: a valid result; the row and lengths arrays have
        // mysql_num_fields entries.
        unsafe {
            let row = mysql_fetch_row(self.ptr);
            if row.is_null() {
                return Ok(None);
            }
            let n = mysql_num_fields(self.ptr) as usize;
            let lengths = mysql_fetch_lengths(self.ptr);
            let mut out = Vec::new();
            for i in 0..n.min(max) {
                let p = *row.add(i);
                out.push(if p.is_null() {
                    None
                } else {
                    Some(std::slice::from_raw_parts(p as *const u8, *lengths.add(i) as usize).to_vec())
                });
            }
            if n > max {
                logs::display(log, LVL_CRIT, LISTMGR_TAG,
                    format!("Output array too small: size = {max}, num_fields = {n}").as_bytes());
                return Err(DB_BUFFER_TOO_SMALL);
            }
            Ok(Some(out))
        }
    }

    /// db_result_nb_records
    pub fn num_rows(&self) -> u64 {
        // SAFETY: a valid result.
        unsafe { mysql_num_rows(self.ptr) }
    }
}

impl Conn {
    /// mysql_error_convert
    fn error_convert(&self, err: u32, verb: bool) -> i32 {
        let log = &self.log;
        match err {
            0 => DB_SUCCESS,
            ER_NO_SUCH_TABLE => DB_NOT_EXISTS,
            ER_DUP_ENTRY => DB_ALREADY_EXISTS,
            ER_TRG_DOES_NOT_EXIST => DB_TRG_NOT_EXISTS,
            ER_BAD_FIELD_ERROR => {
                if verb {
                    logs::display(log, LVL_CRIT, LISTMGR_TAG, b"Invalid DB field");
                }
                DB_INVALID_ARG
            }
            ER_PARSE_ERROR => {
                if verb {
                    logs::display(log, LVL_CRIT, LISTMGR_TAG, b"SQL request parse error");
                }
                DB_REQUEST_FAILED
            }
            ER_LOCK_DEADLOCK => {
                if verb {
                    logs::display(log, LVL_EVENT, LISTMGR_TAG, b"DB deadlock detected");
                }
                DB_DEADLOCK
            }
            ER_LOCK_WAIT_TIMEOUT => {
                if verb {
                    let var = if lamplighter_config::cvt::eq_nocase(&self.engine, b"InnoDB") {
                        "innodb_lock_wait_timeout"
                    } else {
                        "lock_wait_timeout"
                    };
                    logs::display(log, LVL_MAJOR, LISTMGR_TAG,
                        format!("Lock timeout detected. Consider increasing \"{var}\" in MySQL config.").as_bytes());
                }
                DB_DEADLOCK
            }
            CR_COMMANDS_OUT_OF_SYNC | ER_UNKNOWN_STMT_HANDLER | ER_UNKNOWN_ERROR | ER_QUERY_INTERRUPTED
            | ER_SERVER_SHUTDOWN | CR_CONNECTION_ERROR | CR_SERVER_GONE_ERROR | CR_SERVER_LOST | CR_CONN_HOST_ERROR => {
                if verb {
                    logs::display(log, LVL_CRIT, LISTMGR_TAG, format!("DB connection error {err}").as_bytes());
                }
                DB_CONNECT_FAILED
            }
            _ => {
                logs::display(log, if verb { LVL_MAJOR } else { LVL_DEBUG }, LISTMGR_TAG,
                    format!("Unhandled error {err}: default conversion to DB_REQUEST_FAILED").as_bytes());
                DB_REQUEST_FAILED
            }
        }
    }

    /// mysql_error()
    pub fn error(&self) -> Vec<u8> {
        // SAFETY: mysql_error always returns a C string.
        unsafe { CStr::from_ptr(mysql_error(self.ptr)).to_bytes().to_vec() }
    }

    fn errno(&self) -> u32 {
        // SAFETY: a valid handle.
        unsafe { mysql_errno(self.ptr) }
    }

    /// db_connect: connect, retrying connection errors 3 times, a second
    /// apart.
    pub fn connect(cfg: &LmgrConfig, log: &LogState) -> Result<Conn, i32> {
        // SAFETY: mysql_init(NULL) allocates a handle (or returns NULL).
        let ptr = unsafe { mysql_init(std::ptr::null_mut()) };
        if ptr.is_null() {
            logs::display(log, LVL_CRIT, LISTMGR_TAG, b"ERROR: failed to create MySQL client struct");
            return Err(DB_CONNECT_FAILED);
        }
        let conn = Conn { ptr, log: log.clone(), engine: cfg.engine.clone(), db: cfg.db.clone() };
        let reconnect: u8 = 1;
        // SAFETY: MYSQL_OPT_RECONNECT takes a my_bool (1 byte).
        unsafe { mysql_options(ptr, MYSQL_OPT_RECONNECT, &reconnect as *const u8 as *const c_void) };
        let (server, user, password, db) = (cs(&cfg.server), cs(&cfg.user), cs(&cfg.password), cs(&cfg.db));
        let socket = if cfg.socket.is_empty() { None } else { Some(cs(&cfg.socket)) };
        let mut retry = 0u32;
        loop {
            // SAFETY: valid handle and C strings, which outlive the call.
            let ok = unsafe {
                !mysql_real_connect(ptr, server.as_ptr(), user.as_ptr(), password.as_ptr(), db.as_ptr(),
                    cfg.port as c_uint, socket.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()), 0).is_null()
            };
            if ok {
                if retry > 0 {
                    logs::display(log, LVL_CRIT, LISTMGR_TAG,
                        format!("Connection to MySQL server successful after {retry} retries.").as_bytes());
                }
                break;
            }
            let rc = conn.error_convert(conn.errno(), false);
            if retry < 3 && matches!(rc, DB_CONNECT_FAILED | DB_DEADLOCK) {
                logs::display(log, LVL_MAJOR, LISTMGR_TAG,
                    &cat!(b"Failed to connect to MySQL: Error: ", conn.error(), b". Retrying..."));
                retry += 1;
                std::thread::sleep(std::time::Duration::from_secs(1));
            } else {
                logs::display(log, LVL_CRIT, LISTMGR_TAG, &cat!(format!("Failed to connect to MySQL after {retry} retries: Error: "),
                    conn.error(), b". Aborting."));
                // C leaves the handle unclosed (and logs nothing): free it quietly
                std::mem::forget(conn);
                // SAFETY: ptr is not used after this.
                unsafe { mysql_close(ptr) };
                return Err(DB_CONNECT_FAILED);
            }
        }
        logs::display(log, LVL_FULL, LISTMGR_TAG, &cat!(b"Logged on to database '", cfg.db, b"' successfully"));
        Ok(conn)
    }

    /// _db_exec_sql: run a query; with `want_result`, store its result
    /// (DB_NOT_EXISTS when the query returns none).
    pub fn exec(&mut self, query: &[u8], want_result: bool, quiet: bool) -> Result<Option<ResultSet>, i32> {
        let log = self.log.clone();
        logs::display(&log, LVL_FULL, LISTMGR_TAG, &cat!(b"SQL query: ", query));
        let q = lamplighter_config::cstr(query);
        // SAFETY: a valid handle; the query buffer and its length.
        let rc = unsafe { mysql_real_query(self.ptr, q.as_ptr() as *const c_char, q.len() as c_ulong) };
        let dberr = self.errno();
        if rc != 0 {
            let rc = self.error_convert(dberr, !quiet);
            let lvl = if quiet { LVL_DEBUG } else { LVL_EVENT };
            if dberr == ER_DUP_ENTRY {
                logs::display(&log, lvl, LISTMGR_TAG, &cat!(b"A database record already exists for this entry: '", q,
                    b"' (", self.error(), b")"));
            } else if dberr == ER_TRG_DOES_NOT_EXIST {
                logs::display(&log, lvl, LISTMGR_TAG, &cat!(b"Trigger does not exist: '", q, b"' (", self.error(), b")"));
            } else if dberr == ER_NO_SUCH_TABLE {
                logs::display(&log, lvl, LISTMGR_TAG, &cat!(b"Table does not exist: '", q, b"' (", self.error(), b")"));
            } else if !matches!(rc, DB_CONNECT_FAILED | DB_DEADLOCK) {
                logs::display(&log, LVL_MAJOR, LISTMGR_TAG, &cat!(format!("Error {rc} executing query '"), q, b"': ",
                    self.error()));
            }
            return Err(rc);
        }
        if !want_result {
            return Ok(None);
        }
        // SAFETY: a valid handle.
        let res = unsafe { mysql_store_result(self.ptr) };
        if res.is_null() {
            return Err(DB_NOT_EXISTS);
        }
        Ok(Some(ResultSet { ptr: res }))
    }

    /// db_escape_string (mysql_real_escape_string)
    pub fn escape(&self, s: &[u8]) -> Vec<u8> {
        let s = lamplighter_config::cstr(s);
        let mut out = vec![0u8; 2 * s.len() + 1];
        // SAFETY: out holds 2 * len + 1 bytes, the documented worst case.
        let n = unsafe {
            mysql_real_escape_string(self.ptr, out.as_mut_ptr() as *mut c_char, s.as_ptr() as *const c_char,
                                     s.len() as c_ulong)
        };
        out.truncate(n as usize);
        out
    }

    /// mysql_get_server_version
    pub fn server_version(&self) -> u64 {
        // SAFETY: a valid, connected handle.
        unsafe { mysql_get_server_version(self.ptr) as u64 }
    }

    /// db_last_id
    pub fn last_id(&self) -> u64 {
        // SAFETY: a valid handle.
        unsafe { mysql_insert_id(self.ptr) }
    }

    /// db_list_table_info: (field, type, default) of each column, from
    /// SHOW COLUMNS (quietly: a missing table is DB_NOT_EXISTS).
    pub fn list_table_info(&mut self, table: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>, Option<Vec<u8>>)>, i32> {
        let q = cat!(b"SHOW COLUMNS FROM ", table);
        let Some(mut res) = self.exec(&q, true, true)? else {
            logs::display(&self.log, LVL_DEBUG, LISTMGR_TAG, &cat!(table, b" does not exist"));
            return Err(DB_NOT_EXISTS);
        };
        let log = self.log.clone();
        let mut out = Vec::new();
        while let Some(row) = res.next_record(&log, usize::MAX)? {
            let field = |i: usize| row.get(i).cloned().flatten();
            out.push((field(0).unwrap_or_default(), field(1).unwrap_or_default(), field(4)));
        }
        Ok(out)
    }
}
