// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/list_mgr/listmgr_init.c and
// mysql_wrapper.c (db_check_component) (Copyright (C) CEA/DAM, CeCILL-C).

//! ListMgr_Init for the read-only tools (LIF_REPORT_ONLY): check each
//! table and function the configuration implies, and warn about what is
//! missing or would need `lamplighter --alter-db`. Nothing is created,
//! altered or dropped: the C code only writes the schema when it is not
//! report-only, and the Rust tools are report-only.

use lamplighter_config::cat;
use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_DEBUG, LVL_EVENT, LVL_FULL, LVL_MAJOR, LVL_VERB};
use lamplighter_config::modules::LmgrConfig;

use crate::lmgr::get_var;
use crate::mysql::Conn;
use crate::rc::*;
use crate::schema::*;
use crate::LISTMGR_TAG;

const FUNCTIONSET_VERSION: &str = "1.6";

/// A table's columns, as SHOW COLUMNS lists them: (name, type, default).
type Columns = Vec<(Vec<u8>, Vec<u8>, Option<Vec<u8>>)>;

fn log(conn: &Conn, level: i32, msg: &[u8]) {
    logs::display(&conn.log, level, LISTMGR_TAG, msg);
}

/// main_name_compat[]: old column names Robinhood renamed
const MAIN_NAME_COMPAT: &[(&str, &str)] = &[("owner", "uid"), ("gr_name", "gid"), ("no_release", "lhsm_norels"),
    ("no_archive", "lhsm_noarch"), ("soft_rm_time", "rm_time")];

struct Checker<'s, 'r> {
    s: &'s mut Schema<'r>,
    /// LIF_ALTER_NODISP (for ACCT_STAT's primary key)
    no_display: bool,
}

impl Checker<'_, '_> {
    /// _check_field_name
    fn check_name(&self, conn: &Conn, name: &str, idx: usize, table: &str, cols: &Columns) -> bool {
        let Some(col) = cols.get(idx).filter(|_| idx < 64) else {
            log(conn, LVL_CRIT, format!("Database schema: missing field '{name}' in table {table}.").as_bytes());
            return false;
        };
        if col.0 == name.as_bytes() {
            log(conn, LVL_FULL, format!("{table}.{name} field name OK").as_bytes());
            return true;
        }
        log(conn, LVL_DEBUG, &cat!(format!("{table}: '{name}' expected, '"), col.0, b"' found"));
        log(conn, LVL_MAJOR, &cat!(b"Database schema: unexpected field '", col.0,
            format!("' in table {table}: '{name}' expected.")));
        false
    }

    /// check_field_name: on success, move to the next column
    fn check_name_next(&self, conn: &Conn, name: &str, idx: &mut usize, table: &str, cols: &Columns) -> bool {
        if self.check_name(conn, name, *idx, table, cols) {
            *idx += 1;
            true
        } else {
            false
        }
    }

    /// has_extra_field
    fn has_extra(&self, conn: &Conn, idx: usize, table: &str, cols: &Columns, warn: bool) -> bool {
        if idx < 64 {
            if let Some(col) = cols.get(idx) {
                if warn {
                    log(conn, LVL_CRIT, &cat!(b"Database schema: extra field '", col.0, format!("' in table {table}.")));
                }
                return true;
            }
        }
        false
    }

    /// insert_field, report-only: the change is reported, not made
    fn insert_field(&self, conn: &Conn, table: &str, def: u32) -> i32 {
        if !self.no_display {
            log(conn, LVL_CRIT, format!("DB schema change detected: field '{table}.{}' must be added  => Run 'lamplighter --alter-db' to apply this change.",
                self.s.field_name(def)).as_bytes());
        }
        DB_NEED_ALTER
    }

    /// check_and_fix_def, report-only: the type must match (defaults are
    /// not checked)
    fn check_def(&self, conn: &Conn, table: Table, def: u32, db_type: &[u8]) -> i32 {
        let expected = self.s.sql_type(def);
        if !type_matches(db_type, &expected) {
            log(conn, LVL_MAJOR, &cat!(format!("Type for field '{}' (", self.s.field_name(def)), db_type,
                format!(") doesn't match expected type {expected}")));
            if !self.no_display {
                log(conn, LVL_CRIT, format!("DB schema change detected: type of field '{}.{}' must be changed  => Run 'lamplighter --alter-db' to confirm this change.",
                    table.name(), self.s.field_name(def)).as_bytes());
            }
            return DB_NEED_ALTER;
        }
        log(conn, LVL_FULL, format!("{} field type OK", self.s.field_name(def)).as_bytes());
        0
    }

    /// is_next_expected: is this column one of the next fields expected?
    fn is_next_expected(&self, table: Table, col: &[u8], def: u32, allow_func: bool) -> bool {
        let mut cookie = def as i64;
        while let Some(i) = self.s.attr_index_iter(0, &mut cookie) {
            if self.s.match_table(table, i) && (allow_func || !is_funcattr(i)) && self.s.field_name(i).as_bytes() == col {
                return true;
            }
        }
        false
    }

    /// check_and_fix_field, report-only
    #[allow(clippy::too_many_arguments)]
    fn check_field(&self, conn: &Conn, def: u32, idx: &mut usize, table: Table, cols: &mut Columns,
                   compat: Option<&[(&str, &str)]>, allow_func: bool) -> i32 {
        let tname = table.name();
        let fname = self.s.field_name(def);
        loop {
            if self.check_name_next(conn, &fname, idx, tname, cols) {
                return self.check_def(conn, table, def, &cols[*idx - 1].1);
            }
            if *idx >= cols.len() {
                return self.insert_field(conn, tname, def);
            }
            log(conn, LVL_FULL, &cat!(b"Checking if '", cols[*idx].0, b"' is renamed"));
            // check_renamed_db_field
            if let Some(compat) = compat {
                if let Some((old, new)) = compat.iter().find(|(o, _)| o.as_bytes() == cols[*idx].0) {
                    log(conn, LVL_FULL, format!("DB field '{old}' matches an old name for '{new}'").as_bytes());
                    if fname == *new {
                        if !self.no_display {
                            log(conn, LVL_CRIT, format!("DB schema change detected: field '{tname}.{old}' renamed to '{tname}.{new}'  => Run 'lamplighter --alter-db' to apply this change.").as_bytes());
                        }
                        *idx += 1;
                        return DB_NEED_ALTER;
                    }
                    log(conn, LVL_DEBUG, b"Unhandled rename case");
                }
            }
            let later = |cols: &Columns, name: &[u8]| cols[*idx + 1..].iter().position(|c| c.0 == name).map(|p| p + 1);
            if self.is_next_expected(table, &cols[*idx].0, def, allow_func) {
                if let Some(shift) = later(cols, fname.as_bytes()) {
                    log(conn, LVL_EVENT, b"Shuffled DB fields: avoid changing the order of policy definitions to avoid this warning.");
                    cols.swap(*idx, *idx + shift);
                    *idx += 1;
                    return 0;
                }
                return self.insert_field(conn, tname, def);
            }
            if let Some(shift) = later(cols, fname.as_bytes()) {
                log(conn, LVL_FULL, format!("'{fname}' is in next DB fields").as_bytes());
                cols.swap(*idx, *idx + shift);
                continue;
            }
            let old = compat.and_then(|c| c.iter().find(|(_, n)| *n == fname)).map(|(o, _)| *o);
            if let Some(shift) = old.and_then(|o| later(cols, o.as_bytes())) {
                cols.swap(*idx, *idx + shift);
                continue;
            }
            return self.insert_field(conn, tname, def);
        }
    }

    /// drop_extra_fields, report-only: a warning
    fn extra_fields(&self, conn: &Conn, idx: usize, table: Table, cols: &Columns) -> i32 {
        if self.has_extra(conn, idx, table.name(), cols, false) {
            log(conn, LVL_MAJOR, &cat!(format!("Warning: extra fields found in table {}: '", table.name()), cols[idx].0,
                b"'"));
        }
        0
    }

    fn list(&self, conn: &mut Conn, table: &str) -> Result<Columns, i32> {
        conn.list_table_info(table.as_bytes())
    }

    fn schema_error(&self, conn: &Conn) {
        log(conn, LVL_CRIT, &cat!(b"Error checking database schema: ", conn.error()));
    }

    /// The fields of a table checked with check_and_fix_field, in order.
    fn table_fields(&self, pred: impl Fn(&Schema, u32) -> bool) -> Vec<u32> {
        let mut out = Vec::new();
        let mut cookie = -1;
        while let Some(i) = self.s.attr_index_iter(0, &mut cookie) {
            if pred(self.s, i) {
                out.push(i);
            }
        }
        out
    }

    fn check_vars(&mut self, conn: &mut Conn) -> i32 {
        match self.list(conn, VAR_TABLE) {
            Ok(cols) => {
                let mut idx = 0;
                if !self.check_name_next(conn, "varname", &mut idx, VAR_TABLE, &cols)
                    || !self.check_name_next(conn, "value", &mut idx, VAR_TABLE, &cols)
                    || self.has_extra(conn, idx, VAR_TABLE, &cols, true) {
                    return DB_BAD_SCHEMA;
                }
                0
            }
            Err(DB_NOT_EXISTS) => DB_NOT_EXISTS,
            Err(rc) => {
                self.schema_error(conn);
                rc
            }
        }
    }

    /// check_table_stripe_info (Lustre builds)
    fn check_stripe_info(&mut self, conn: &mut Conn) -> i32 {
        let cols = match self.list(conn, STRIPE_INFO_TABLE) {
            Ok(c) => c,
            Err(DB_NOT_EXISTS) => return DB_NOT_EXISTS,
            Err(rc) => {
                self.schema_error(conn);
                return rc;
            }
        };
        let t = STRIPE_INFO_TABLE;
        let mut idx = 0;
        if !self.check_name_next(conn, "id", &mut idx, t, &cols) {
            return DB_BAD_SCHEMA;
        }
        // check_field_name_type("validator", "INT"): a type of 2.5.3 and
        // older is converted by the daemon, refused by the reports
        if !self.check_name(conn, "validator", idx, t, &cols) {
            return DB_BAD_SCHEMA;
        }
        if !type_matches(&cols[idx].1, "INT") {
            log(conn, LVL_CRIT, format!("Incompatible DB type for {t}.validator").as_bytes());
            return DB_BAD_SCHEMA;
        }
        idx += 1;
        for name in ["stripe_count", "stripe_size", "pool_name"] {
            if !self.check_name_next(conn, name, &mut idx, t, &cols) {
                return DB_BAD_SCHEMA;
            }
        }
        if self.has_extra(conn, idx, t, &cols, true) {
            return DB_BAD_SCHEMA;
        }
        DB_SUCCESS
    }

    /// check_table_stripe_items (Lustre builds)
    fn check_stripe_items(&mut self, conn: &mut Conn) -> i32 {
        let cols = match self.list(conn, STRIPE_ITEMS_TABLE) {
            Ok(c) => c,
            Err(DB_NOT_EXISTS) => return DB_NOT_EXISTS,
            Err(rc) => {
                self.schema_error(conn);
                return rc;
            }
        };
        let t = STRIPE_ITEMS_TABLE;
        let mut idx = 0;
        for name in ["id", "stripe_index", "ostidx", "details"] {
            if !self.check_name_next(conn, name, &mut idx, t, &cols) {
                return DB_BAD_SCHEMA;
            }
        }
        if self.has_extra(conn, idx, t, &cols, true) {
            return DB_BAD_SCHEMA;
        }
        DB_SUCCESS
    }

    fn check_main(&mut self, conn: &mut Conn) -> i32 {
        let mut cols = match self.list(conn, MAIN_TABLE) {
            Ok(c) => c,
            Err(DB_NOT_EXISTS) => return DB_NOT_EXISTS,
            Err(rc) => {
                self.schema_error(conn);
                return rc;
            }
        };
        let mut idx = 0;
        if !self.check_name_next(conn, "id", &mut idx, MAIN_TABLE, &cols) {
            return DB_BAD_SCHEMA;
        }
        let mut need_alter = false;
        for i in self.table_fields(|_, i| is_main_field(i) && !is_funcattr(i)) {
            match self.check_field(conn, i, &mut idx, Table::Main, &mut cols, Some(MAIN_NAME_COMPAT), false) {
                0 => {}
                DB_NEED_ALTER => need_alter = true,
                rc => return rc,
            }
        }
        self.extra_fields(conn, idx, Table::Main, &cols);
        if need_alter { DB_NEED_ALTER } else { 0 }
    }

    fn check_dnames(&mut self, conn: &mut Conn) -> i32 {
        let cols = match self.list(conn, DNAMES_TABLE) {
            Ok(c) => c,
            Err(DB_NOT_EXISTS) => return DB_NOT_EXISTS,
            Err(rc) => {
                self.schema_error(conn);
                return rc;
            }
        };
        let mut idx = 0;
        if !self.check_name_next(conn, "id", &mut idx, DNAMES_TABLE, &cols)
            || !self.check_name_next(conn, "pkn", &mut idx, DNAMES_TABLE, &cols) {
            return DB_BAD_SCHEMA;
        }
        for i in self.table_fields(|_, i| is_names_field(i) && !is_funcattr(i)) {
            // check_field with no type or default
            if !self.check_name_next(conn, &self.s.field_name(i), &mut idx, DNAMES_TABLE, &cols) {
                return DB_BAD_SCHEMA;
            }
        }
        if self.has_extra(conn, idx, DNAMES_TABLE, &cols, true) {
            return DB_BAD_SCHEMA;
        }
        0
    }

    fn check_annex(&mut self, conn: &mut Conn) -> i32 {
        let mut cols = match self.list(conn, ANNEX_TABLE) {
            Ok(c) => c,
            Err(DB_NOT_EXISTS) => return DB_NOT_EXISTS,
            Err(rc) => {
                self.schema_error(conn);
                return rc;
            }
        };
        let mut idx = 0;
        if !self.check_name_next(conn, "id", &mut idx, ANNEX_TABLE, &cols) {
            return DB_BAD_SCHEMA;
        }
        for i in self.table_fields(|_, i| is_annex_field(i) && !is_funcattr(i)) {
            let rc = self.check_field(conn, i, &mut idx, Table::Annex, &mut cols, None, false);
            if rc != 0 {
                return rc;
            }
        }
        self.extra_fields(conn, idx, Table::Annex, &cols);
        0
    }

    /// acct_drop_or_warn, report-only
    fn acct_warn(&self, conn: &Conn) -> i32 {
        log(conn, LVL_CRIT, b"DB schema change detected: modification in ACCT_STAT requires to drop and repopulate the table => Run 'lamplighter --alter-db' to apply this change.");
        DB_NEED_ALTER
    }

    fn check_acct(&mut self, conn: &mut Conn) -> i32 {
        let mut cols = match self.list(conn, ACCT_TABLE) {
            Ok(c) => c,
            Err(DB_NOT_EXISTS) => {
                log(conn, LVL_VERB, b"Accounting stats not available");
                self.s.disable_acct();
                return DB_SUCCESS;
            }
            Err(rc) => {
                self.schema_error(conn);
                return rc;
            }
        };
        let mut idx = 0;
        for i in self.table_fields(|s, i| s.is_acct_pk(i)) {
            self.no_display = true;
            let rc = self.check_field(conn, i, &mut idx, Table::AcctPk, &mut cols, Some(MAIN_NAME_COMPAT), false);
            self.no_display = false;
            match rc {
                0 => {}
                DB_NEED_ALTER => return self.acct_warn(conn),
                rc => return rc,
            }
        }
        for i in self.table_fields(|s, i| s.is_acct_field(i)) {
            let rc = self.check_field(conn, i, &mut idx, Table::AcctVal, &mut cols, Some(MAIN_NAME_COMPAT), false);
            if rc != 0 {
                return rc;
            }
        }
        if !self.check_name_next(conn, ACCT_FIELD_COUNT, &mut idx, ACCT_TABLE, &cols) {
            return self.acct_warn(conn);
        }
        for sz in SZ_FIELDS {
            if !self.check_name_next(conn, sz, &mut idx, ACCT_TABLE, &cols) {
                return DB_BAD_SCHEMA;
            }
        }
        self.extra_fields(conn, idx, Table::Acct, &cols);
        0
    }

    fn check_softrm(&mut self, conn: &mut Conn) -> i32 {
        let mut cols = match self.list(conn, SOFT_RM_TABLE) {
            Ok(c) => c,
            Err(DB_NOT_EXISTS) => return DB_NOT_EXISTS,
            Err(rc) => {
                self.schema_error(conn);
                return rc;
            }
        };
        let mut idx = 0;
        let mut need_alter = false;
        if !self.check_name_next(conn, "id", &mut idx, SOFT_RM_TABLE, &cols) {
            if cols.first().map(|c| c.0.as_slice()) == Some(b"fid") {
                log(conn, LVL_CRIT, b"DB schema change detected: field 'SOFT_RM.fid' renamed to 'SOFT_RM.id'  => Run 'lamplighter --alter-db' to apply this change.");
                need_alter = true;
            } else {
                return DB_BAD_SCHEMA;
            }
        }
        for i in self.table_fields(|s, i| s.is_softrm_field(i)) {
            match self.check_field(conn, i, &mut idx, Table::Softrm, &mut cols, Some(MAIN_NAME_COMPAT), true) {
                0 => {}
                DB_NEED_ALTER => need_alter = true,
                rc => return rc,
            }
        }
        self.extra_fields(conn, idx, Table::Softrm, &cols);
        if need_alter { DB_NEED_ALTER } else { 0 }
    }
}

/// db_check_component(DBOBJ_FUNCTION)
fn check_function(conn: &mut Conn, name: &str) -> i32 {
    let q = cat!(b"SHOW FUNCTION STATUS WHERE DB='", conn.db.clone(), format!("' AND NAME='{name}'"));
    let mut res = match conn.exec(&q, true, false) {
        Ok(Some(r)) => r,
        Ok(None) => return DB_NOT_EXISTS,
        Err(rc) => return rc,
    };
    let l = conn.log.clone();
    match res.next_record(&l, usize::MAX) {
        Ok(Some(_)) => {
            log(conn, LVL_FULL, format!("Function {name} exists").as_bytes());
            if let Ok(Some(_)) = res.next_record(&l, usize::MAX) {
                log(conn, LVL_CRIT, format!("Unexpected multiple definition of {name}").as_bytes());
                return DB_BAD_SCHEMA;
            }
            0
        }
        _ => DB_NOT_EXISTS,
    }
}

/// check_functions_version
fn check_functions_version(conn: &mut Conn) -> i32 {
    match get_var(conn, "VersionFunctionSet") {
        Ok(v) => {
            if v != FUNCTIONSET_VERSION.as_bytes() {
                log(conn, LVL_MAJOR, &cat!(b"Wrong functions version (in DB: ", v,
                    format!(", expected: {FUNCTIONSET_VERSION}). Reports output might be incorrect.")));
                return DB_BAD_SCHEMA;
            }
            log(conn, LVL_FULL, &cat!(b"Functions version is up-to-date (", v, b")"));
            0
        }
        Err(DB_NOT_EXISTS) => {
            log(conn, LVL_MAJOR, format!("No function versioning (expected: {FUNCTIONSET_VERSION}). Reports output might be incorrect.").as_bytes());
            DB_BAD_SCHEMA
        }
        Err(rc) => {
            log(conn, LVL_CRIT, &cat!(b"Error getting functions version: ", conn.error()));
            rc
        }
    }
}

/// ListMgr_Init(LIF_REPORT_ONLY). On success, the schema (its
/// accounting masks) is as the checks left it.
pub fn init_report_only(cfg: &LmgrConfig, schema: &mut Schema, log_state: &LogState) -> i32 {
    if schema.uid_gid_as_numbers {
        init_default_ids(log_state);
    }
    let mut conn = match Conn::connect(cfg, log_state) {
        Ok(c) => c,
        Err(rc) => return rc,
    };
    log(&conn, LVL_DEBUG, b"Checking database schema");
    let create_all_functions = check_functions_version(&mut conn) != DB_SUCCESS;
    let mut ck = Checker { s: schema, no_display: false };
    // o_list[], triggers excluded (report-only)
    let mut objects: Vec<(&str, &str)> = vec![("table", VAR_TABLE), ("table", MAIN_TABLE), ("table", DNAMES_TABLE),
        ("table", ANNEX_TABLE), ("function", SZRANGE_FUNC), ("table", ACCT_TABLE)];
    if cfg!(feature = "lustre") {
        objects.extend([("table", STRIPE_INFO_TABLE), ("table", STRIPE_ITEMS_TABLE)]);
    }
    objects.extend([("table", SOFT_RM_TABLE), ("function", ONE_PATH_FUNC), ("function", THIS_PATH_FUNC)]);
    for (kind, name) in objects {
        let rc = if kind == "function" && create_all_functions {
            DB_NOT_EXISTS
        } else {
            match name {
                VAR_TABLE => ck.check_vars(&mut conn),
                MAIN_TABLE => ck.check_main(&mut conn),
                DNAMES_TABLE => ck.check_dnames(&mut conn),
                ANNEX_TABLE => ck.check_annex(&mut conn),
                ACCT_TABLE => ck.check_acct(&mut conn),
                SOFT_RM_TABLE => ck.check_softrm(&mut conn),
                STRIPE_INFO_TABLE => ck.check_stripe_info(&mut conn),
                STRIPE_ITEMS_TABLE => ck.check_stripe_items(&mut conn),
                f => check_function(&mut conn, f),
            }
        };
        match rc {
            DB_SUCCESS => {}
            DB_NOT_EXISTS => log(&conn, LVL_MAJOR, format!("WARNING: {kind} {name} does not exist").as_bytes()),
            DB_NEED_ALTER => log(&conn, LVL_MAJOR, format!("WARNING: ALTER required on {kind} {name}").as_bytes()),
            rc => return rc,
        }
    }
    DB_SUCCESS
}

/// init_default_field_values: with numeric uids, the default owner and
/// group are nobody's (only their warnings matter to the reports).
fn init_default_ids(log: &LogState) {
    let found = |user: bool, name: &str| -> bool {
        let n = std::ffi::CString::new(name).expect("no NUL");
        let mut buf = vec![0 as libc::c_char; 4096];
        // SAFETY: valid pointers and buffer length.
        unsafe {
            if user {
                let mut pw: libc::passwd = std::mem::zeroed();
                let mut r: *mut libc::passwd = std::ptr::null_mut();
                libc::getpwnam_r(n.as_ptr(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut r) == 0 && !r.is_null()
            } else {
                let mut gr: libc::group = std::mem::zeroed();
                let mut r: *mut libc::group = std::ptr::null_mut();
                libc::getgrnam_r(n.as_ptr(), &mut gr, buf.as_mut_ptr(), buf.len(), &mut r) == 0 && !r.is_null()
            }
        }
    };
    if !found(true, "nobody") {
        logs::display(log, LVL_MAJOR, LISTMGR_TAG, b"Warning: couldn't resolve uid for user 'nobody'");
    }
    if !found(false, "nobody") && !found(false, "nogroup") {
        logs::display(log, LVL_MAJOR, LISTMGR_TAG, b"Warning: couldn't resolve gid for group 'nogroup' or 'nobody'");
    }
}
