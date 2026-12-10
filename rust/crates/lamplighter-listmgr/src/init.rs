// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/list_mgr/listmgr_init.c and
// mysql_wrapper.c (db_check_component, db_drop_component,
// db_create_trigger) (Copyright (C) CEA/DAM, CeCILL-C).

//! ListMgr_Init: check each table, function and trigger the configuration
//! implies, and (for the daemon) create what is missing and alter what
//! changed. Report-only (the read-only tools): nothing is created, altered
//! or dropped; what is missing, or would need `lamplighter --alter-db`, is
//! reported. Without `--alter-db`, the daemon creates missing tables,
//! functions and triggers, fixes columns' defaults (a light change), and
//! stops on any change of columns; with it, it adds, drops, renames and
//! retypes columns.
//!
//! C bugs fixed (doc/RUST-PLAN.md): after a column was added in the place
//! of a missing one, the next one missing was added after the same
//! column (the previous column was never moved on: a test `rc ==
//! DB_SUCCESS && rc == DB_NEED_ALTER`), so two missing columns came in
//! reverse order; and a new default meant to replace NULL values was
//! announced ("Updating previous NULL values") but never applied.

use lamplighter_config::attrs::{AttrMask, ATTR_INDEX_FLG_SMINFO};
use lamplighter_config::cat;
use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_DEBUG, LVL_EVENT, LVL_FULL, LVL_MAJOR, LVL_VERB};
use lamplighter_config::modules::LmgrConfig;
use lamplighter_config::smi::DbType;

use crate::lmgr::{get_var, set_var};
use crate::mysql::Conn;
use crate::rc::*;
use crate::schema::*;
use crate::LISTMGR_TAG;

const FUNCTIONSET_VERSION: &str = "1.6";
const TRIGGERSET_VERSION: &str = "1.6";
const VERSION_VAR_FUNC: &str = "VersionFunctionSet";
const VERSION_VAR_TRIG: &str = "VersionTriggerSet";
const ACCT_TRIGGER_INSERT: &str = "ACCT_ENTRY_INSERT";
const ACCT_TRIGGER_UPDATE: &str = "ACCT_ENTRY_UPDATE";
const ACCT_TRIGGER_DELETE: &str = "ACCT_ENTRY_DELETE";
/// PK_TYPE
const PK_TYPE: &str = "VARBINARY(64)";
/// MAX_POOL_LEN - 1
const POOL_NAME_LEN: u32 = 16;
/// STRIPE_DETAIL_SZ
const STRIPE_DETAIL_SZ: u32 = 20;
/// MAX_DB_FIELDS
const MAX_DB_FIELDS: usize = 64;
/// SZ_PROFIL_COUNT
const SZ_PROFIL_COUNT: usize = 10;

/// lmgr_init_flags
pub const LIF_REPORT_ONLY: u32 = 1 << 0;
pub const LIF_ALTER_DB: u32 = 1 << 1;
pub const LIF_ALTER_NODISP: u32 = 1 << 2;

/// A table's columns, as SHOW COLUMNS lists them: (name, type, default).
type Columns = Vec<(Vec<u8>, Vec<u8>, Option<Vec<u8>>)>;

fn log(conn: &Conn, level: i32, msg: &[u8]) {
    logs::display(&conn.log, level, LISTMGR_TAG, msg);
}

/// main_name_compat[]: old column names Robinhood renamed
const MAIN_NAME_COMPAT: &[(&str, &str)] = &[("owner", "uid"), ("gr_name", "gid"), ("no_release", "lhsm_norels"),
    ("no_archive", "lhsm_noarch"), ("soft_rm_time", "rm_time")];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Obj {
    Table,
    Function,
    Trigger,
}

impl Obj {
    /// dbobj2str
    fn name(self) -> &'static str {
        match self {
            Obj::Table => "table",
            Obj::Function => "function",
            Obj::Trigger => "trigger",
        }
    }

    fn sql(self) -> &'static str {
        match self {
            Obj::Table => "TABLE",
            Obj::Function => "FUNCTION",
            Obj::Trigger => "TRIGGER",
        }
    }
}

struct Checker<'s, 'r, 'c> {
    s: &'s mut Schema<'r>,
    cfg: &'c LmgrConfig,
    report_only: bool,
    alter_db: bool,
    /// LIF_ALTER_NODISP
    no_display: bool,
    /// lmgr_config.acct
    acct: bool,
    /// acct_info_table
    acct_src: &'static str,
    default_uid: i64,
    default_gid: i64,
}

impl Checker<'_, '_, '_> {
    // --- column checks ---------------------------------------------------------------

    /// _check_field_name
    fn check_name(&self, conn: &Conn, name: &str, idx: usize, table: &str, cols: &Columns) -> bool {
        let Some(col) = cols.get(idx).filter(|_| idx < MAX_DB_FIELDS) else {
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
        if idx < MAX_DB_FIELDS {
            if let Some(col) = cols.get(idx) {
                if warn {
                    log(conn, LVL_CRIT, &cat!(b"Database schema: extra field '", col.0, format!("' in table {table}.")));
                }
                return true;
            }
        }
        false
    }

    /// default_field_value, printed as SQL (printdbtype)
    fn default_value(&self, i: u32) -> Option<String> {
        use lamplighter_config::attrs::*;
        match i {
            ATTR_INDEX_TYPE => return Some("'file'".into()),
            ATTR_INDEX_UID | ATTR_INDEX_GID => {
                return Some(if self.s.uid_gid_as_numbers {
                    (if i == ATTR_INDEX_UID { self.default_uid } else { self.default_gid } as i32).to_string()
                } else {
                    "'unknown'".into()
                });
            }
            ATTR_INDEX_PROJID => return Some("0".into()),
            _ => {}
        }
        if is_status_field(i) {
            return Some("''".into());
        }
        if is_sm_info_field(i) {
            // (every status manager attribute defaults to 0, or NULL)
            let def = self.s.reg.attrs[(i & !ATTR_INDEX_FLG_SMINFO) as usize].def;
            return if def.db_type == DbType::Text { None } else { Some("0".into()) };
        }
        if self.s.is_acct_field(i) {
            return Some("0".into());
        }
        None
    }

    /// append_field_def: "<name> <type>[ DEFAULT <value>]"
    fn field_def(&self, i: u32) -> String {
        if is_status_field(i) {
            return format!("{} {} DEFAULT ''", self.s.field_name(i), self.s.sql_type(i));
        }
        if is_sm_info_field(i) {
            // (append_field with the definition's own default: NULL for text)
            let def = self.s.reg.attrs[(i & !ATTR_INDEX_FLG_SMINFO) as usize].def;
            let d = if def.db_type == DbType::Text { "NULL" } else { "0" };
            return format!("{} {} DEFAULT {d}", self.s.field_name(i), self.s.sql_type(i));
        }
        let mut out = format!("{} {}", self.s.field_name(i), self.s.sql_type(i));
        if let Some(d) = self.default_value(i) {
            out.push_str(" DEFAULT ");
            out.push_str(&d);
        }
        out
    }

    /// append_field_def as a following column: C's status columns come
    /// after a bare ',' (append_status_def), the others after ', '
    fn next_field_def(&self, i: u32) -> String {
        format!("{}{}", if is_status_field(i) { "," } else { ", " }, self.field_def(i))
    }

    /// check_field_type
    fn check_type(&self, conn: &Conn, i: u32, db_type: &[u8]) -> bool {
        let expected = self.s.sql_type(i);
        if !type_matches(db_type, &expected) {
            log(conn, LVL_MAJOR, &cat!(format!("Type for field '{}' (", self.s.field_name(i)), db_type,
                format!(") doesn't match expected type {expected}")));
            return false;
        }
        log(conn, LVL_FULL, format!("{} field type OK", self.s.field_name(i)).as_bytes());
        true
    }

    /// check_field_default
    fn check_default(&self, conn: &Conn, i: u32, val: Option<&[u8]>) -> bool {
        let expect = self.default_value(i);
        let fname = self.s.field_name(i);
        let Some(val) = val else {
            if expect.is_none() {
                return true;
            }
            log(conn, LVL_MAJOR, format!("Default value for field '{fname}' should not be NULL").as_bytes());
            return false;
        };
        let Some(mut expect) = expect else {
            log(conn, LVL_MAJOR, &cat!(format!("NULL default value expected for '{fname}' (current is "), val, b")"));
            return false;
        };
        // (the database reports a string default unquoted)
        if expect.starts_with('\'') {
            expect = expect[1..expect.len() - 1].to_string();
        }
        if lamplighter_config::cstr(val) != expect.as_bytes() {
            log(conn, LVL_MAJOR, &cat!(format!("Default value for field '{fname}' ("), val,
                format!(") doesn't match expected value {expect}")));
            return false;
        }
        log(conn, LVL_FULL, format!("{fname} field default OK").as_bytes());
        true
    }

    // --- changes -------------------------------------------------------------------------

    /// estimated_time, as the " (estim. duration: ~...)" the messages add
    fn estimated(&self, conn: &mut Conn, table: &str, per_sec: f32) -> String {
        let q = format!("SELECT COUNT(*) FROM {table}");
        let count = match conn.exec(q.as_bytes(), true, false) {
            Ok(Some(mut r)) => {
                let l = conn.log.clone();
                match r.next_record(&l, 1) {
                    Ok(Some(row)) => row.first().cloned().flatten()
                        .and_then(|v| std::str::from_utf8(&v).ok().and_then(|s| s.parse::<u64>().ok())),
                    _ => None,
                }
            }
            _ => None,
        };
        let Some(count) = count else {
            log(conn, LVL_DEBUG, format!("Warning: lmgr_table_count({table}) failed").as_bytes());
            return String::new();
        };
        let estimated = (count as f32 / per_sec) as i64;
        if estimated > 0 {
            format!(" (estim. duration: ~{})",
                String::from_utf8_lossy(&lamplighter_config::cvt::format_duration_float(estimated)))
        } else {
            String::new()
        }
    }

    fn sql_failed(&self, conn: &Conn, what: String) {
        log(conn, LVL_CRIT, &cat!(what.as_bytes(), b": Error: ", conn.error()));
    }

    /// insert_field: add the column `def` after `prev` (or at the end)
    fn insert_field(&self, conn: &mut Conn, table: &str, def: u32, prev: Option<&str>) -> i32 {
        let fname = self.s.field_name(def);
        if !self.alter_db {
            if !self.no_display {
                log(conn, LVL_CRIT, format!("DB schema change detected: field '{table}.{fname}' must be added  => Run 'lamplighter --alter-db' to apply this change.").as_bytes());
            }
            return DB_NEED_ALTER;
        }
        let t = self.estimated(conn, table, 68000.0);
        match prev {
            Some(p) => log(conn, LVL_MAJOR, format!("=> Inserting field '{fname}' in table {table} after '{p}'{t}")
                .as_bytes()),
            None => log(conn, LVL_MAJOR, format!("=> Appending field '{fname}' in table {table}{t}").as_bytes()),
        }
        let mut q = format!("ALTER TABLE {table} ADD {}", self.field_def(def));
        if let Some(p) = prev {
            q.push_str(&format!(" AFTER {p}"));
        }
        log(conn, LVL_VERB, format!("sql> {q}").as_bytes());
        if let Err(rc) = conn.exec(q.as_bytes(), false, false) {
            self.sql_failed(conn, format!("Failed to insert field '{fname}'"));
            return rc;
        }
        log(conn, LVL_MAJOR, format!("{table}.{fname} successfully inserted").as_bytes());
        0
    }

    /// drop_field
    fn drop_field(&self, conn: &mut Conn, table: &str, field: &[u8]) -> i32 {
        let f = String::from_utf8_lossy(field).into_owned();
        if !self.alter_db {
            if !self.no_display {
                log(conn, LVL_CRIT, format!("DB schema change detected: field '{table}.{f}' must be DROPPED  => Run 'lamplighter --alter-db' to confirm this change.").as_bytes());
            }
            return DB_NEED_ALTER;
        }
        let t = self.estimated(conn, table, 61000.0);
        log(conn, LVL_MAJOR, format!("=> Dropping field '{f}' from table {table}{t}").as_bytes());
        let q = format!("ALTER TABLE {table} DROP {f}");
        log(conn, LVL_VERB, format!("sql> {q}").as_bytes());
        if let Err(rc) = conn.exec(q.as_bytes(), false, false) {
            self.sql_failed(conn, format!("Failed to drop field '{f}'"));
            return rc;
        }
        log(conn, LVL_MAJOR, format!("{table}.{f} successfully dropped.").as_bytes());
        0
    }

    /// change_field_type (and its default)
    fn change_field_type(&self, conn: &mut Conn, table: Table, def: u32) -> i32 {
        let (tname, fname) = (table.name(), self.s.field_name(def));
        let t = self.estimated(conn, tname, 80000.0);
        log(conn, LVL_MAJOR, format!("Converting type of '{tname}.{fname}'{t}").as_bytes());
        log(conn, LVL_MAJOR, format!("Converting type of '{tname}.{fname}'...").as_bytes());
        let mut q = format!("ALTER TABLE {tname} MODIFY COLUMN {fname} {}", self.s.sql_type(def));
        if let Some(d) = self.default_value(def) {
            q.push_str(" DEFAULT ");
            q.push_str(&d);
        }
        if let Err(rc) = conn.exec(q.as_bytes(), false, false) {
            self.sql_failed(conn, "Failed to run database conversion".into());
            return rc;
        }
        log(conn, LVL_MAJOR, format!("{tname}.{fname} successfully converted").as_bytes());
        0
    }

    /// change_field_default. C announced the update of the NULL values but
    /// never ran it (C bug fixed).
    fn change_field_default(&self, conn: &mut Conn, table: Table, def: u32, update_null: bool) -> i32 {
        let (tname, fname) = (table.name(), self.s.field_name(def));
        log(conn, LVL_MAJOR, format!("Changing default value of '{tname}.{fname}'...").as_bytes());
        let defval = self.default_value(def);
        let q = format!("ALTER TABLE {tname} ALTER COLUMN {fname} SET DEFAULT {}",
            defval.as_deref().unwrap_or("NULL"));
        log(conn, LVL_VERB, format!("sql> {q}").as_bytes());
        if let Err(rc) = conn.exec(q.as_bytes(), false, false) {
            self.sql_failed(conn, format!("Failed to alter field '{fname}'"));
            return rc;
        }
        log(conn, LVL_MAJOR, format!("{tname}.{fname} default successfully changed").as_bytes());
        let Some(d) = defval.filter(|_| update_null) else { return 0 };
        let q = format!("UPDATE {tname} SET {fname}={d} WHERE {fname} is NULL");
        log(conn, LVL_MAJOR, format!("Updating previous NULL values of '{tname}.{fname}'...").as_bytes());
        log(conn, LVL_VERB, format!("sql> {q}").as_bytes());
        if let Err(rc) = conn.exec(q.as_bytes(), false, false) {
            self.sql_failed(conn, format!("Failed to update field '{fname}'"));
            return rc;
        }
        0
    }

    /// change_field_name
    fn change_field_name(&self, conn: &mut Conn, table: &str, old: &str, new: &str, def: u32) -> i32 {
        let t = self.estimated(conn, table, 60000.0);
        log(conn, LVL_MAJOR, format!("=> Renaming old field '{table}.{old}' to '{new}'{t}").as_bytes());
        let q = format!("ALTER TABLE {table} CHANGE {old} {}", self.field_def(def));
        log(conn, LVL_VERB, format!("sql> {q}").as_bytes());
        if let Err(rc) = conn.exec(q.as_bytes(), false, false) {
            self.sql_failed(conn, format!("Failed to rename field '{old}' to '{new}'"));
            return rc;
        }
        log(conn, LVL_MAJOR, format!("{table}.{old} successfully renamed to {table}.{new}").as_bytes());
        0
    }

    /// change_id_field
    fn change_id_field(&self, conn: &mut Conn, table: &str, old: &str, new: &str) -> i32 {
        let q = format!("ALTER TABLE {table} CHANGE {old} {new} {PK_TYPE}");
        log(conn, LVL_VERB, format!("sql> {q}").as_bytes());
        if let Err(rc) = conn.exec(q.as_bytes(), false, false) {
            self.sql_failed(conn, format!("Failed to rename field '{old}' to '{new}'"));
            return rc;
        }
        log(conn, LVL_MAJOR, format!("{table}.{old} successfully renamed to {table}.{new}").as_bytes());
        0
    }

    /// convert_field_type
    fn convert_field_type(&self, conn: &mut Conn, table: &str, field: &str, typ: &str) -> i32 {
        let t = self.estimated(conn, table, 100000.0);
        let q = format!("ALTER TABLE {table} MODIFY COLUMN {field} {typ}");
        log(conn, LVL_MAJOR, format!("Converting type of {table}.{field} to '{typ}'...{t}").as_bytes());
        if let Err(rc) = conn.exec(q.as_bytes(), false, false) {
            self.sql_failed(conn, "Failed to run database conversion".into());
            return rc;
        }
        log(conn, LVL_MAJOR, format!("{table}.{field} successfully converted").as_bytes());
        0
    }

    /// check_and_fix_def: the column's type, then (not for reports) its
    /// default
    fn check_and_fix_def(&self, conn: &mut Conn, table: Table, def: u32, db_type: &[u8], db_default: Option<&[u8]>)
        -> i32 {
        let mut default_set = false;
        if !self.check_type(conn, def, db_type) {
            if !self.alter_db {
                if !self.no_display {
                    log(conn, LVL_CRIT, format!("DB schema change detected: type of field '{}.{}' must be changed  => Run 'lamplighter --alter-db' to confirm this change.",
                        table.name(), self.s.field_name(def)).as_bytes());
                }
                return DB_NEED_ALTER;
            }
            let rc = self.change_field_type(conn, table, def);
            if rc != 0 {
                return rc;
            }
            default_set = true;
        }
        if self.report_only {
            return 0;
        }
        if !default_set && !self.check_default(conn, def, db_default) {
            // (a light change: no --alter-db needed)
            let rc = self.change_field_default(conn, table, def, db_default.is_none());
            if rc != 0 {
                return rc;
            }
        }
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

    /// check_and_fix_field
    #[allow(clippy::too_many_arguments)]
    fn check_field(&self, conn: &mut Conn, def: u32, idx: &mut usize, table: Table, cols: &mut Columns,
                   compat: Option<&[(&str, &str)]>, last: &mut String, allow_func: bool) -> i32 {
        let tname = table.name();
        let fname = self.s.field_name(def);
        // is_next_db_field: the shift of `name` among the columns after idx
        let later = |cols: &Columns, idx: usize, name: &[u8]| cols[idx + 1..].iter().position(|c| c.0 == name)
            .map(|p| p + 1);
        loop {
            if self.check_name_next(conn, &fname, idx, tname, cols) {
                let (t, d) = (cols[*idx - 1].1.clone(), cols[*idx - 1].2.clone());
                let rc = self.check_and_fix_def(conn, table, def, &t, d.as_deref());
                if rc != 0 {
                    return rc;
                }
                *last = String::from_utf8_lossy(&cols[*idx - 1].0).into_owned();
                return 0;
            }
            // the end of the table: append
            if *idx >= cols.len() {
                let rc = self.insert_field(conn, tname, def, None);
                if rc == 0 || rc == DB_NEED_ALTER {
                    *last = fname.clone();
                }
                return rc;
            }
            log(conn, LVL_FULL, &cat!(b"Checking if '", cols[*idx].0, b"' is renamed"));
            // check_renamed_db_field
            if let Some(compat) = compat {
                if let Some((old, new)) = compat.iter().find(|(o, _)| o.as_bytes() == cols[*idx].0) {
                    log(conn, LVL_FULL, format!("DB field '{old}' matches an old name for '{new}'").as_bytes());
                    if fname == *new {
                        let rc = if !self.alter_db {
                            if !self.no_display {
                                log(conn, LVL_CRIT, format!("DB schema change detected: field '{tname}.{old}' renamed to '{tname}.{new}'  => Run 'lamplighter --alter-db' to apply this change.").as_bytes());
                            }
                            DB_NEED_ALTER
                        } else {
                            let rc = self.change_field_name(conn, tname, old, new, def);
                            if rc != 0 {
                                return rc;
                            }
                            0
                        };
                        *last = fname.clone();
                        *idx += 1;
                        return rc;
                    }
                    log(conn, LVL_DEBUG, b"Unhandled rename case");
                }
            }
            if self.is_next_expected(table, &cols[*idx].0, def, allow_func) {
                if let Some(shift) = later(cols, *idx, fname.as_bytes()) {
                    log(conn, LVL_EVENT, b"Shuffled DB fields: avoid changing the order of policy definitions to avoid this warning.");
                    cols.swap(*idx, *idx + shift);
                    *last = String::from_utf8_lossy(&cols[*idx].0).into_owned();
                    *idx += 1;
                    return 0;
                }
                let rc = self.insert_field(conn, tname, def, Some(last.as_str()));
                // (C never moved `last` on here: C bug fixed)
                if rc == 0 || rc == DB_NEED_ALTER {
                    *last = fname.clone();
                }
                return rc;
            }
            if let Some(shift) = later(cols, *idx, fname.as_bytes()) {
                log(conn, LVL_FULL, format!("'{fname}' is in next DB fields").as_bytes());
                cols.swap(*idx, *idx + shift);
                continue;
            }
            let old = compat.and_then(|c| c.iter().find(|(_, n)| *n == fname)).map(|(o, _)| *o);
            if let Some(shift) = old.and_then(|o| later(cols, *idx, o.as_bytes())) {
                cols.swap(*idx, *idx + shift);
                continue;
            }
            let rc = self.insert_field(conn, tname, def, Some(last.as_str()));
            if rc == 0 || rc == DB_NEED_ALTER {
                *last = fname.clone();
            }
            return rc;
        }
    }

    /// drop_extra_fields (report-only: a warning)
    fn drop_extra_fields(&self, conn: &mut Conn, mut idx: usize, table: Table, cols: &Columns) -> i32 {
        if !self.has_extra(conn, idx, table.name(), cols, !self.report_only) {
            return 0;
        }
        if self.report_only {
            log(conn, LVL_MAJOR, &cat!(format!("Warning: extra fields found in table {}: '", table.name()), cols[idx].0,
                b"'"));
            return 0;
        }
        let (mut need_alter, mut rc) = (false, 0);
        while idx < cols.len() {
            rc = self.drop_field(conn, table.name(), &cols[idx].0.clone());
            if rc != 0 && rc != DB_NEED_ALTER {
                return rc;
            }
            if rc == DB_NEED_ALTER {
                need_alter = true;
            }
            idx += 1;
        }
        if rc == 0 && need_alter { DB_NEED_ALTER } else { rc }
    }

    fn list(&self, conn: &mut Conn, table: &str) -> Result<Columns, i32> {
        conn.list_table_info(table.as_bytes())
    }

    fn schema_error(&self, conn: &Conn) {
        log(conn, LVL_CRIT, &cat!(b"Error checking database schema: ", conn.error()));
    }

    /// The fields of a table, in order.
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

    /// Read a table's columns; a failure other than a missing table is
    /// logged.
    fn columns(&self, conn: &mut Conn, table: &str) -> Result<Columns, i32> {
        match self.list(conn, table) {
            Ok(c) => Ok(c),
            Err(DB_NOT_EXISTS) => Err(DB_NOT_EXISTS),
            Err(rc) => {
                self.schema_error(conn);
                Err(rc)
            }
        }
    }

    /// append_engine
    fn engine(&self) -> String {
        let e = String::from_utf8_lossy(&self.cfg.engine).into_owned();
        let mut out = format!(" ENGINE={e}");
        if e.eq_ignore_ascii_case("TokuDB") {
            out.push_str(&format!(" COMPRESSION={}", String::from_utf8_lossy(&self.cfg.tokudb_compression)));
        }
        out
    }

    /// run_create_table
    fn run_create_table(&self, conn: &mut Conn, table: &str, request: &str) -> i32 {
        log(conn, LVL_FULL, format!("Table creation request =\n{request}").as_bytes());
        if let Err(rc) = conn.exec(request.as_bytes(), false, false) {
            self.sql_failed(conn, format!("Failed to create table {table}"));
            return rc;
        }
        log(conn, LVL_VERB, format!("Table {table} created successfully").as_bytes());
        DB_SUCCESS
    }

    /// run_create_index
    fn run_create_index(&self, conn: &mut Conn, table: &str, field: &str, request: &str) -> i32 {
        log(conn, LVL_FULL, format!("Index creation request =\n{request}").as_bytes());
        if let Err(rc) = conn.exec(request.as_bytes(), false, false) {
            self.sql_failed(conn, format!("Failed to create index of {table}({field})"));
            return rc;
        }
        log(conn, LVL_VERB, format!("Index on {table}({field}) created successfully").as_bytes());
        DB_SUCCESS
    }

    /// The indexes of a table's indexed fields.
    fn create_indexes(&self, conn: &mut Conn, table: &str, pred: impl Fn(&Schema, u32) -> bool) -> i32 {
        for i in self.table_fields(|s, i| pred(s, i) && is_indexed_field(i)) {
            let f = self.s.field_name(i);
            let rc = self.run_create_index(conn, table, &f, &format!("CREATE INDEX {f}_index ON {table}({f})"));
            if rc != 0 {
                return rc;
            }
        }
        DB_SUCCESS
    }

    // --- tables --------------------------------------------------------------------------

    fn check_vars(&mut self, conn: &mut Conn) -> i32 {
        let cols = match self.columns(conn, VAR_TABLE) {
            Ok(c) => c,
            Err(rc) => return rc,
        };
        let mut idx = 0;
        if !self.check_name_next(conn, "varname", &mut idx, VAR_TABLE, &cols)
            || !self.check_name_next(conn, "value", &mut idx, VAR_TABLE, &cols)
            || self.has_extra(conn, idx, VAR_TABLE, &cols, true) {
            return DB_BAD_SCHEMA;
        }
        0
    }

    fn create_vars(&mut self, conn: &mut Conn) -> i32 {
        let q = format!("CREATE TABLE {VAR_TABLE} (varname VARCHAR(255) PRIMARY KEY, value TEXT){}", self.engine());
        self.run_create_table(conn, VAR_TABLE, &q)
    }

    fn check_main(&mut self, conn: &mut Conn) -> i32 {
        let mut cols = match self.columns(conn, MAIN_TABLE) {
            Ok(c) => c,
            Err(rc) => return rc,
        };
        let mut idx = 0;
        if !self.check_name_next(conn, "id", &mut idx, MAIN_TABLE, &cols) {
            return DB_BAD_SCHEMA;
        }
        let mut last = "id".to_string();
        let mut need_alter = false;
        for i in self.table_fields(|_, i| is_main_field(i) && !is_funcattr(i)) {
            match self.check_field(conn, i, &mut idx, Table::Main, &mut cols, Some(MAIN_NAME_COMPAT), &mut last, false) {
                0 => {}
                DB_NEED_ALTER => need_alter = true,
                rc => return rc,
            }
        }
        let rc = self.drop_extra_fields(conn, idx, Table::Main, &cols);
        if rc != 0 {
            return rc;
        }
        if need_alter { DB_NEED_ALTER } else { 0 }
    }

    fn create_main(&mut self, conn: &mut Conn) -> i32 {
        let mut q = format!("CREATE TABLE {MAIN_TABLE} (id {PK_TYPE} PRIMARY KEY");
        for i in self.table_fields(|_, i| is_main_field(i) && !is_funcattr(i)) {
            q.push_str(&self.next_field_def(i));
        }
        q.push(')');
        q.push_str(&self.engine());
        let rc = self.run_create_table(conn, MAIN_TABLE, &q);
        if rc != 0 {
            return rc;
        }
        self.create_indexes(conn, MAIN_TABLE, |_, i| is_main_field(i))
    }

    fn check_dnames(&mut self, conn: &mut Conn) -> i32 {
        let cols = match self.columns(conn, DNAMES_TABLE) {
            Ok(c) => c,
            Err(rc) => return rc,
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

    fn create_dnames(&mut self, conn: &mut Conn) -> i32 {
        let mut q = format!("CREATE TABLE {DNAMES_TABLE} (id {PK_TYPE}, pkn VARBINARY(40) PRIMARY KEY");
        for i in self.table_fields(|_, i| is_names_field(i) && !is_funcattr(i)) {
            q.push_str(&self.next_field_def(i));
        }
        q.push(')');
        q.push_str(&self.engine());
        let rc = self.run_create_table(conn, DNAMES_TABLE, &q);
        if rc != 0 {
            return rc;
        }
        let rc = self.create_indexes(conn, DNAMES_TABLE, |_, i| is_names_field(i));
        if rc != 0 {
            return rc;
        }
        // (needed to build the entries' full paths)
        self.run_create_index(conn, DNAMES_TABLE, "id", &format!("CREATE INDEX id_index ON {DNAMES_TABLE}(id)"))
    }

    fn check_annex(&mut self, conn: &mut Conn) -> i32 {
        let mut cols = match self.columns(conn, ANNEX_TABLE) {
            Ok(c) => c,
            Err(rc) => return rc,
        };
        let mut idx = 0;
        if !self.check_name_next(conn, "id", &mut idx, ANNEX_TABLE, &cols) {
            return DB_BAD_SCHEMA;
        }
        let mut last = "id".to_string();
        for i in self.table_fields(|_, i| is_annex_field(i) && !is_funcattr(i)) {
            let rc = self.check_field(conn, i, &mut idx, Table::Annex, &mut cols, None, &mut last, false);
            if rc != 0 {
                return rc;
            }
        }
        self.drop_extra_fields(conn, idx, Table::Annex, &cols)
    }

    fn create_annex(&mut self, conn: &mut Conn) -> i32 {
        let mut q = format!("CREATE TABLE {ANNEX_TABLE} (id {PK_TYPE} PRIMARY KEY");
        for i in self.table_fields(|_, i| is_annex_field(i) && !is_funcattr(i)) {
            q.push_str(&self.next_field_def(i));
        }
        q.push(')');
        q.push_str(&self.engine());
        let rc = self.run_create_table(conn, ANNEX_TABLE, &q);
        if rc != 0 {
            return rc;
        }
        self.create_indexes(conn, ANNEX_TABLE, |_, i| is_annex_field(i))
    }

    /// check_table_stripe_info (Lustre builds)
    fn check_stripe_info(&mut self, conn: &mut Conn) -> i32 {
        let cols = match self.columns(conn, STRIPE_INFO_TABLE) {
            Ok(c) => c,
            Err(rc) => return rc,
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
            if self.report_only {
                log(conn, LVL_CRIT, format!("Incompatible DB type for {t}.validator").as_bytes());
                return DB_BAD_SCHEMA;
            }
            log(conn, LVL_MAJOR, format!("Detected type change for {t}.validator (<= 2.5.3): running conversion")
                .as_bytes());
            let rc = self.convert_field_type(conn, t, "validator", "INT");
            if rc != 0 {
                return rc;
            }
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

    fn create_stripe_info(&mut self, conn: &mut Conn) -> i32 {
        let q = format!("CREATE TABLE {STRIPE_INFO_TABLE} (id {PK_TYPE} PRIMARY KEY, validator INT, stripe_count INT UNSIGNED, stripe_size INT UNSIGNED, pool_name VARBINARY({POOL_NAME_LEN})){}",
            self.engine());
        self.run_create_table(conn, STRIPE_INFO_TABLE, &q)
    }

    /// check_table_stripe_items (Lustre builds)
    fn check_stripe_items(&mut self, conn: &mut Conn) -> i32 {
        let cols = match self.columns(conn, STRIPE_ITEMS_TABLE) {
            Ok(c) => c,
            Err(rc) => return rc,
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

    fn create_stripe_items(&mut self, conn: &mut Conn) -> i32 {
        let q = format!("CREATE TABLE {STRIPE_ITEMS_TABLE} (id {PK_TYPE}, stripe_index INT UNSIGNED, ostidx INT UNSIGNED, details BINARY({STRIPE_DETAIL_SZ})){}",
            self.engine());
        let rc = self.run_create_table(conn, STRIPE_ITEMS_TABLE, &q);
        if rc != 0 {
            return rc;
        }
        let rc = self.run_create_index(conn, STRIPE_ITEMS_TABLE, "id",
            &format!("CREATE INDEX id_index ON {STRIPE_ITEMS_TABLE}(id)"));
        if rc != 0 {
            return rc;
        }
        self.run_create_index(conn, STRIPE_ITEMS_TABLE, "ostidx",
            &format!("CREATE INDEX ost_index ON {STRIPE_ITEMS_TABLE}(ostidx)"))
    }

    /// acct_drop_or_warn
    fn acct_drop_or_warn(&mut self, conn: &mut Conn, affects_trig: &mut bool) -> i32 {
        if !self.alter_db {
            log(conn, LVL_CRIT, b"DB schema change detected: modification in ACCT_STAT requires to drop and repopulate the table => Run 'lamplighter --alter-db' to apply this change.");
            return DB_NEED_ALTER;
        }
        log(conn, LVL_CRIT, b"DB schema change detected: dropping and repopulating table ACCT_STAT");
        match drop_component(conn, Obj::Table, ACCT_TABLE) {
            DB_SUCCESS | DB_NOT_EXISTS => {
                log(conn, LVL_CRIT, b"Primary key of ACCT_STAT table changed. Triggers will be updated.");
                *affects_trig = true;
                // (re-created as missing)
                DB_NOT_EXISTS
            }
            rc => {
                self.sql_failed(conn, "Failed to drop table".into());
                rc
            }
        }
    }

    fn check_acct(&mut self, conn: &mut Conn, affects_trig: &mut bool) -> i32 {
        let mut cols = match self.list(conn, ACCT_TABLE) {
            Ok(c) => c,
            Err(DB_NOT_EXISTS) => {
                if self.report_only {
                    log(conn, LVL_VERB, b"Accounting stats not available");
                    self.s.disable_acct();
                    self.acct = false;
                    return DB_SUCCESS;
                }
                return DB_NOT_EXISTS;
            }
            Err(rc) => {
                self.schema_error(conn);
                return rc;
            }
        };
        // a daemon without accounting: the table would become inconsistent
        if !self.acct && !self.report_only {
            log(conn, LVL_MAJOR, b"Accounting is disabled: dropping table ACCT_STAT");
            let rc = drop_component(conn, Obj::Table, ACCT_TABLE);
            if rc != DB_SUCCESS {
                self.sql_failed(conn, "Failed to drop table".into());
            }
            return rc;
        }
        let mut idx = 0;
        let mut last = String::new();
        for i in self.table_fields(|s, i| s.is_acct_pk(i)) {
            // (the primary key: only shuffling, never a change: no
            // --alter-db, nor a message asking for it)
            let (alter, nodisp) = (self.alter_db, self.no_display);
            self.alter_db = false;
            self.no_display = true;
            let rc = self.check_field(conn, i, &mut idx, Table::AcctPk, &mut cols, Some(MAIN_NAME_COMPAT), &mut last,
                false);
            self.alter_db = alter;
            self.no_display = nodisp;
            match rc {
                0 => {}
                DB_NEED_ALTER => return self.acct_drop_or_warn(conn, affects_trig),
                rc => return rc,
            }
        }
        for i in self.table_fields(|s, i| s.is_acct_field(i)) {
            let rc = self.check_field(conn, i, &mut idx, Table::AcctVal, &mut cols, Some(MAIN_NAME_COMPAT), &mut last,
                false);
            if rc != 0 {
                return rc;
            }
        }
        if !self.check_name_next(conn, ACCT_FIELD_COUNT, &mut idx, ACCT_TABLE, &cols) {
            return self.acct_drop_or_warn(conn, affects_trig);
        }
        for sz in SZ_FIELDS {
            if !self.check_name_next(conn, sz, &mut idx, ACCT_TABLE, &cols) {
                return DB_BAD_SCHEMA;
            }
        }
        self.drop_extra_fields(conn, idx, Table::Acct, &cols)
    }

    /// attrmask2fieldlist for ACCT_STAT
    fn acct_list(&self, out: &mut String, m: &AttrMask, prefix: &str, suffix: &str, leading: bool) {
        let mut n = 0;
        for i in self.table_fields(|s, i| mask_test(m, i) && s.match_table(Table::Acct, i)) {
            if leading || n > 0 {
                out.push(',');
            }
            out.push_str(&format!("{prefix}{}{suffix}", self.s.field_name(i)));
            n += 1;
        }
    }

    /// attrmask2fieldoperation for ACCT_STAT
    fn acct_operation(&self, out: &mut String, m: &AttrMask, prefix: &str, op: char) {
        let mut n = 0;
        for i in self.table_fields(|s, i| mask_test(m, i) && s.match_table(Table::Acct, i)) {
            let f = self.s.field_name(i);
            out.push_str(&format!("{}{f}=CAST({f} as SIGNED){op}CAST({prefix}{f} as SIGNED)", if n == 0 { "" } else { "," }));
            n += 1;
        }
    }

    /// attrmask2fieldcomparison for ACCT_STAT
    fn acct_comparison(&self, out: &mut String, m: &AttrMask, left: &str, right: &str, cmp: &str, sep: &str) {
        let mut n = 0;
        for i in self.table_fields(|s, i| mask_test(m, i) && s.match_table(Table::Acct, i)) {
            let f = self.s.field_name(i);
            out.push_str(&format!("{} {left}{f}{cmp}{right}{f} ", if n == 0 { "" } else { sep }));
            n += 1;
        }
    }

    fn populate_acct(&mut self, conn: &mut Conn) -> i32 {
        let t = self.estimated(conn, MAIN_TABLE, 25000.0);
        log(conn, LVL_MAJOR, format!("Populating accounting table from existing DB contents. This can take a while...{t}")
            .as_bytes());
        logs::flush_all();
        let (pk, val) = (self.s.acct_pk_attr_set, self.s.acct_attr_set);
        let mut q = format!("INSERT INTO {ACCT_TABLE}(");
        self.acct_list(&mut q, &pk, "", "", false);
        self.acct_list(&mut q, &val, "", "", true);
        q.push_str(&format!(", {ACCT_FIELD_COUNT}"));
        size_range_fields(&mut q, true, "");
        q.push_str(") SELECT ");
        self.acct_list(&mut q, &pk, "", "", false);
        self.acct_list(&mut q, &val, "SUM(", ")", true);
        q.push_str(",COUNT(id),SUM(size=0)");
        let mut i = 1;
        while i < SZ_PROFIL_COUNT - 1 {
            q.push_str(&format!(",SUM({SZRANGE_FUNC}(size)={})", i - 1));
            i += 1;
        }
        q.push_str(&format!(",SUM({SZRANGE_FUNC}(size)>={})", i - 1));
        q.push_str(&format!(" FROM {}  GROUP BY ", self.acct_src));
        self.acct_list(&mut q, &pk, "", "", false);
        if let Err(rc) = conn.exec(q.as_bytes(), false, false) {
            self.sql_failed(conn, "Failed to populate accounting table".into());
            // (an ACCT_STAT table must be populated: drop it)
            if drop_component(conn, Obj::Table, ACCT_TABLE) != 0 {
                self.sql_failed(conn, "Failed to drop table".into());
            }
            return rc;
        }
        0
    }

    fn create_acct(&mut self, conn: &mut Conn) -> i32 {
        if !self.acct {
            return DB_SUCCESS;
        }
        let mut q = format!("CREATE TABLE {ACCT_TABLE} (");
        let mut first = true;
        for i in self.table_fields(|s, i| s.is_acct_pk(i)) {
            q.push_str(&if first { self.field_def(i) } else { self.next_field_def(i) });
            first = false;
        }
        for i in self.table_fields(|s, i| s.is_acct_field(i)) {
            q.push_str(&if first { self.field_def(i) } else { self.next_field_def(i) });
        }
        q.push_str(&format!(", {ACCT_FIELD_COUNT} BIGINT UNSIGNED DEFAULT 0"));
        for sz in SZ_FIELDS {
            q.push_str(&format!(", {sz} BIGINT UNSIGNED DEFAULT 0"));
        }
        q.push_str(", PRIMARY KEY ( ");
        let pk: Vec<String> = self.table_fields(|s, i| s.is_acct_pk(i)).into_iter().map(|i| self.s.field_name(i)).collect();
        q.push_str(&pk.join(", "));
        q.push_str("))");
        q.push_str(&self.engine());
        let rc = self.run_create_table(conn, ACCT_TABLE, &q);
        if rc != 0 {
            return rc;
        }
        self.populate_acct(conn)
    }

    fn check_softrm(&mut self, conn: &mut Conn) -> i32 {
        let mut cols = match self.columns(conn, SOFT_RM_TABLE) {
            Ok(c) => c,
            Err(rc) => return rc,
        };
        let mut idx = 0;
        let mut need_alter = false;
        if !self.check_name_next(conn, "id", &mut idx, SOFT_RM_TABLE, &cols) {
            if cols.first().map(|c| c.0.as_slice()) == Some(b"fid") {
                if !self.alter_db {
                    log(conn, LVL_CRIT, b"DB schema change detected: field 'SOFT_RM.fid' renamed to 'SOFT_RM.id'  => Run 'lamplighter --alter-db' to apply this change.");
                    need_alter = true;
                } else {
                    let rc = self.change_id_field(conn, SOFT_RM_TABLE, "fid", "id");
                    if rc != 0 {
                        return rc;
                    }
                    idx += 1;
                }
            } else {
                return DB_BAD_SCHEMA;
            }
        }
        let mut last = "id".to_string();
        for i in self.table_fields(|s, i| s.is_softrm_field(i)) {
            match self.check_field(conn, i, &mut idx, Table::Softrm, &mut cols, Some(MAIN_NAME_COMPAT), &mut last, true) {
                0 => {}
                DB_NEED_ALTER => need_alter = true,
                rc => return rc,
            }
        }
        let rc = self.drop_extra_fields(conn, idx, Table::Softrm, &cols);
        if rc != 0 {
            return rc;
        }
        if need_alter { DB_NEED_ALTER } else { 0 }
    }

    fn create_softrm(&mut self, conn: &mut Conn) -> i32 {
        let mut q = format!("CREATE TABLE {SOFT_RM_TABLE} (id {PK_TYPE} PRIMARY KEY");
        for i in self.table_fields(|s, i| s.is_softrm_field(i)) {
            q.push_str(&self.next_field_def(i));
        }
        q.push(')');
        q.push_str(&self.engine());
        let rc = self.run_create_table(conn, SOFT_RM_TABLE, &q);
        if rc != 0 {
            return rc;
        }
        self.create_indexes(conn, SOFT_RM_TABLE, |s, i| s.is_softrm_field(i))
    }

    // --- functions and triggers ---------------------------------------------------------

    fn check_triggers_version(&self, conn: &mut Conn) -> i32 {
        if !self.acct && !self.report_only {
            log(conn, LVL_VERB, b"Accounting is disabled: all triggers will be dropped.");
            return DB_SUCCESS;
        } else if self.report_only {
            return DB_SUCCESS;
        }
        match get_var(conn, VERSION_VAR_TRIG) {
            Ok(v) if v == TRIGGERSET_VERSION.as_bytes() => {
                log(conn, LVL_FULL, &cat!(b"Triggers version is up-to-date (", v, b")"));
                DB_SUCCESS
            }
            Ok(v) => {
                log(conn, LVL_MAJOR, &cat!(b"Wrong triggers version (in DB: ", v,
                    format!(", expected: {TRIGGERSET_VERSION}). Existing triggers will be dropped and re-created.")));
                DB_BAD_SCHEMA
            }
            Err(DB_NOT_EXISTS) => {
                log(conn, LVL_MAJOR, format!("No trigger versioning (expected: {TRIGGERSET_VERSION}). Existing triggers will be dropped and re-created.").as_bytes());
                DB_BAD_SCHEMA
            }
            Err(rc) => {
                log(conn, LVL_CRIT, &cat!(b"Error getting trigger version: ", conn.error()));
                rc
            }
        }
    }

    /// check_trig_acct_*: without accounting, the trigger is dropped
    fn check_trigger(&self, conn: &mut Conn, name: &str) -> i32 {
        if !self.acct {
            if !self.report_only {
                log(conn, LVL_DEBUG, format!("Dropping trigger {name}").as_bytes());
                match drop_component(conn, Obj::Trigger, name) {
                    DB_NOT_SUPPORTED => log(conn, LVL_MAJOR, b"Triggers are not supported with this database. Not a big issue (wanted to disable it)"),
                    DB_SUCCESS | DB_TRG_NOT_EXISTS => {}
                    rc => {
                        // (no space before "trigger": C's message)
                        self.sql_failed(conn, format!("Failed to drop {name}trigger"));
                        return rc;
                    }
                }
            }
            return DB_SUCCESS;
        }
        check_component(conn, Obj::Trigger, name, Some(self.acct_src))
    }

    /// The trigger, dropped then created (db_create_trigger)
    fn create_trigger(&self, conn: &mut Conn, name: &str, event: &str, body: &str) -> i32 {
        match drop_component(conn, Obj::Trigger, name) {
            DB_SUCCESS | DB_TRG_NOT_EXISTS => {}
            rc => {
                self.sql_failed(conn, format!("Failed to drop {name} trigger"));
                return rc;
            }
        }
        let q = format!("CREATE TRIGGER {name} {event} ON {} FOR EACH ROW BEGIN {body} END", self.acct_src);
        if let Err(rc) = conn.exec(q.as_bytes(), false, false) {
            self.sql_failed(conn, format!("Failed to create {name} trigger"));
            return rc;
        }
        log(conn, LVL_VERB, format!("Trigger {name} created successfully").as_bytes());
        DB_SUCCESS
    }

    fn create_trig_insert(&self, conn: &mut Conn) -> i32 {
        let (pk, val) = (self.s.acct_pk_attr_set, self.s.acct_attr_set);
        let mut q = format!("DECLARE val INT;SET val={SZRANGE_FUNC}(NEW.size);INSERT INTO {ACCT_TABLE}(");
        self.acct_list(&mut q, &pk, "", "", false);
        self.acct_list(&mut q, &val, "", "", true);
        q.push_str(&format!(", {ACCT_FIELD_COUNT}"));
        size_range_fields(&mut q, true, "");
        q.push_str(") VALUES (");
        self.acct_list(&mut q, &pk, "NEW.", "", false);
        self.acct_list(&mut q, &val, "NEW.", "", true);
        q.push_str(",1");
        size_range_val(&mut q, true, "NEW.", "val");
        q.push_str(") ON DUPLICATE KEY UPDATE ");
        self.acct_operation(&mut q, &val, "NEW.", '+');
        q.push_str(&format!(", {ACCT_FIELD_COUNT}={ACCT_FIELD_COUNT}+1"));
        size_range_op(&mut q, true, "NEW.", "val", '+');
        q.push(';');
        self.create_trigger(conn, ACCT_TRIGGER_INSERT, "AFTER INSERT", &q)
    }

    fn create_trig_delete(&self, conn: &mut Conn) -> i32 {
        let (pk, val) = (self.s.acct_pk_attr_set, self.s.acct_attr_set);
        let mut q = format!("DECLARE val INT;SET val={SZRANGE_FUNC}(OLD.size);UPDATE {ACCT_TABLE} SET ");
        self.acct_operation(&mut q, &val, "OLD.", '-');
        q.push_str(&format!(", {ACCT_FIELD_COUNT}={ACCT_FIELD_COUNT}-1"));
        size_range_op(&mut q, true, "OLD.", "val", '-');
        q.push_str(" WHERE ");
        self.acct_comparison(&mut q, &pk, "", "OLD.", "=", "AND");
        q.push(';');
        self.create_trigger(conn, ACCT_TRIGGER_DELETE, "BEFORE DELETE", &q)
    }

    fn create_trig_update(&self, conn: &mut Conn) -> i32 {
        let (pk, val) = (self.s.acct_pk_attr_set, self.s.acct_attr_set);
        let mut q = format!("DECLARE val_old,val_new INT;SET val_old={SZRANGE_FUNC}(OLD.size);SET val_new={SZRANGE_FUNC}(NEW.size);IF ");
        // the owner and group unchanged
        self.acct_comparison(&mut q, &pk, "NEW.", "OLD.", "=", "AND");
        q.push_str("THEN \n\t IF ");
        self.acct_comparison(&mut q, &val, "NEW.", "OLD.", "<>", "OR");
        q.push_str(&format!("THEN \n\t\t UPDATE {ACCT_TABLE} SET "));
        let mut first = true;
        for i in self.table_fields(|s, i| s.is_acct_field(i)) {
            let f = self.s.field_name(i);
            q.push_str(&format!("{}{f}=CAST({f} as SIGNED)+CAST(NEW.{f} as SIGNED)-CAST(OLD.{f} as SIGNED)",
                if first { "" } else { "," }));
            first = false;
        }
        q.push_str(&format!("{}{}=CAST({} as SIGNED)-CAST((OLD.size=0) as SIGNED)+CAST((NEW.size=0) as SIGNED)",
            if first { "" } else { "," }, SZ_FIELDS[0], SZ_FIELDS[0]));
        let mut i = 1;
        while i < SZ_PROFIL_COUNT - 1 {
            q.push_str(&format!(",{0}=CAST({0} as SIGNED)-CAST((val_old={1}) as SIGNED)+CAST((val_new={1}) as SIGNED)",
                SZ_FIELDS[i], i - 1));
            i += 1;
        }
        q.push_str(&format!(",{0}=CAST({0} as SIGNED)-CAST((val_old>={1}) as SIGNED)+CAST((val_new>={1}) as SIGNED)",
            SZ_FIELDS[i], i - 1));
        q.push_str(" WHERE ");
        self.acct_comparison(&mut q, &pk, "", "NEW.", "=", "AND");
        q.push_str("; \n\t END IF; \nELSEIF ");
        // the owner or group changed
        self.acct_comparison(&mut q, &pk, "NEW.", "OLD.", "<>", "OR");
        q.push_str(&format!("THEN \n\tINSERT INTO {ACCT_TABLE}("));
        self.acct_list(&mut q, &pk, "", "", false);
        self.acct_list(&mut q, &val, "", "", true);
        q.push_str(&format!(", {ACCT_FIELD_COUNT}"));
        size_range_fields(&mut q, true, "");
        q.push_str(") VALUES (");
        self.acct_list(&mut q, &pk, "NEW.", "", false);
        self.acct_list(&mut q, &val, "NEW.", "", true);
        q.push_str(",1");
        size_range_val(&mut q, true, "NEW.", "val_new");
        q.push_str(") \n\tON DUPLICATE KEY UPDATE ");
        self.acct_operation(&mut q, &val, "NEW.", '+');
        q.push_str(&format!(", {ACCT_FIELD_COUNT}={ACCT_FIELD_COUNT}+1"));
        size_range_op(&mut q, true, "NEW.", "val_new", '+');
        q.push_str(&format!(";\n\tUPDATE {ACCT_TABLE} SET "));
        self.acct_operation(&mut q, &val, "OLD.", '-');
        q.push_str(&format!(", {ACCT_FIELD_COUNT}={ACCT_FIELD_COUNT}-1 "));
        size_range_op(&mut q, true, "OLD.", "val_old", '-');
        q.push_str(" WHERE ");
        self.acct_comparison(&mut q, &pk, "", "OLD.", "=", "AND");
        q.push_str(";\nEND IF;\n");
        self.create_trigger(conn, ACCT_TRIGGER_UPDATE, "AFTER UPDATE", &q)
    }

    /// A function, dropped then created.
    fn create_function(&self, conn: &mut Conn, name: &str, request: &str) -> i32 {
        match drop_component(conn, Obj::Function, name) {
            DB_SUCCESS | DB_NOT_EXISTS => {}
            rc => {
                self.sql_failed(conn, format!("Failed to drop function '{name}'"));
                return rc;
            }
        }
        if let Err(rc) = conn.exec(request.as_bytes(), false, false) {
            self.sql_failed(conn, format!("Failed to create function '{name}'"));
            return rc;
        }
        DB_SUCCESS
    }

    fn create_func_szrange(&self, conn: &mut Conn) -> i32 {
        // (do not change a function without changing FUNCTIONSET_VERSION)
        self.create_function(conn, SZRANGE_FUNC, &format!("CREATE FUNCTION {SZRANGE_FUNC}(sz BIGINT UNSIGNED) RETURNS INT DETERMINISTIC BEGIN     RETURN IF(sz=0,-1,FLOOR(LOG2(sz)/5)); END"))
    }

    fn create_func_onepath(&self, conn: &mut Conn) -> i32 {
        let (path, name) = (FIELD_INFOS[ATTR_INDEX_FULLPATH_U].size, FIELD_INFOS[ATTR_INDEX_NAME_U].size);
        self.create_function(conn, ONE_PATH_FUNC, &format!("CREATE FUNCTION {ONE_PATH_FUNC}(param {PK_TYPE}) RETURNS VARBINARY({path}) DETERMINISTIC READS SQL DATA BEGIN DECLARE p VARBINARY({path}) DEFAULT NULL; DECLARE pid {PK_TYPE} DEFAULT NULL; DECLARE n VARBINARY({name}) DEFAULT NULL; DECLARE EXIT HANDLER FOR NOT FOUND RETURN CONCAT(pid,'/',p); SELECT parent_id, name INTO pid, p from NAMES WHERE id=param LIMIT 1; LOOP SELECT parent_id, name INTO pid, n from NAMES WHERE id=pid LIMIT 1; SELECT CONCAT( n, '/', p) INTO p; END LOOP; END"))
    }

    fn create_func_thispath(&self, conn: &mut Conn) -> i32 {
        let (path, name) = (FIELD_INFOS[ATTR_INDEX_FULLPATH_U].size, FIELD_INFOS[ATTR_INDEX_NAME_U].size);
        self.create_function(conn, THIS_PATH_FUNC, &format!("CREATE FUNCTION {THIS_PATH_FUNC}(pid_arg {PK_TYPE}, n_arg VARBINARY({name})) RETURNS VARBINARY({path}) DETERMINISTIC READS SQL DATA BEGIN DECLARE p VARBINARY({path}) DEFAULT NULL; DECLARE pid {PK_TYPE} DEFAULT NULL; DECLARE n VARBINARY({name}) DEFAULT NULL; DECLARE EXIT HANDLER FOR NOT FOUND RETURN CONCAT(pid,'/',p); SET pid=pid_arg; SET p=n_arg; LOOP SELECT parent_id, name INTO pid, n from NAMES WHERE id=pid LIMIT 1; SELECT CONCAT( n, '/', p) INTO p; END LOOP; END"))
    }
}

const ATTR_INDEX_FULLPATH_U: usize = lamplighter_config::attrs::ATTR_INDEX_FULLPATH as usize;
const ATTR_INDEX_NAME_U: usize = lamplighter_config::attrs::ATTR_INDEX_NAME as usize;

/// append_size_range_fields
fn size_range_fields(out: &mut String, leading: bool, prefix: &str) {
    for (i, sz) in SZ_FIELDS.iter().enumerate() {
        out.push_str(&format!("{}{prefix}{sz}", if leading || i > 0 { "," } else { "" }));
    }
}

/// append_size_range_val
fn size_range_val(out: &mut String, leading: bool, prefix: &str, alias: &str) {
    let value = if alias.is_empty() { format!("{SZRANGE_FUNC}({prefix}size)") } else { alias.to_string() };
    out.push_str(&format!("{}{prefix}size=0", if leading { "," } else { "" }));
    let mut i = 1;
    while i < SZ_PROFIL_COUNT - 1 {
        out.push_str(&format!(",{value}={}", i - 1));
        i += 1;
    }
    out.push_str(&format!(",{value}>={}", i - 1));
}

/// append_size_range_op
fn size_range_op(out: &mut String, leading: bool, prefix: &str, alias: &str, op: char) {
    let value = if alias.is_empty() { format!("{SZRANGE_FUNC}({prefix}size)") } else { alias.to_string() };
    let lead = if leading { "," } else { "" };
    let s0 = SZ_FIELDS[0];
    if op == '-' {
        out.push_str(&format!("{lead}{s0}=CAST({s0} as SIGNED){op}CAST(({prefix}size=0) as SIGNED)"));
        let mut i = 1;
        while i < SZ_PROFIL_COUNT - 1 {
            out.push_str(&format!(", {0}=CAST({0} as SIGNED){op}CAST(({value}={1}) as SIGNED)", SZ_FIELDS[i], i - 1));
            i += 1;
        }
        out.push_str(&format!(", {0}=CAST({0} as SIGNED){op}CAST(({value}>={1}) as SIGNED)", SZ_FIELDS[i], i - 1));
    } else {
        out.push_str(&format!("{lead}{s0}={s0}{op}({prefix}size=0)"));
        let mut i = 1;
        while i < SZ_PROFIL_COUNT - 1 {
            out.push_str(&format!(", {0}={0}{op}({value}={1})", SZ_FIELDS[i], i - 1));
            i += 1;
        }
        out.push_str(&format!(", {0}={0}{op}({value}>={1})", SZ_FIELDS[i], i - 1));
    }
}

/// db_drop_component
fn drop_component(conn: &mut Conn, kind: Obj, name: &str) -> i32 {
    let q = if conn.server_version() < 50032 {
        (format!("DROP {} {name} ", kind.sql()), true)
    } else {
        (format!("DROP {} IF EXISTS {name} ", kind.sql()), false)
    };
    match conn.exec(q.0.as_bytes(), false, q.1) {
        Ok(_) => DB_SUCCESS,
        Err(rc) => rc,
    }
}

/// db_check_component (functions and triggers)
fn check_component(conn: &mut Conn, kind: Obj, name: &str, arg: Option<&str>) -> i32 {
    let db = conn.db.clone();
    let q = match kind {
        Obj::Trigger => cat!(b"SELECT EVENT_OBJECT_TABLE FROM INFORMATION_SCHEMA.TRIGGERS WHERE TRIGGER_SCHEMA='", db,
            format!("'AND TRIGGER_NAME='{name}'")),
        _ => cat!(b"SHOW FUNCTION STATUS WHERE DB='", db, format!("' AND NAME='{name}'")),
    };
    let mut res = match conn.exec(&q, true, false) {
        Ok(Some(r)) => r,
        Ok(None) | Err(DB_NOT_EXISTS) => {
            log(conn, LVL_DEBUG, format!("{name} does not exist").as_bytes());
            return DB_NOT_EXISTS;
        }
        Err(rc) => return rc,
    };
    let l = conn.log.clone();
    let Ok(Some(row)) = res.next_record(&l, usize::MAX) else { return DB_NOT_EXISTS };
    if kind == Obj::Function {
        log(conn, LVL_FULL, format!("Function {name} exists").as_bytes());
        if let Ok(Some(_)) = res.next_record(&l, usize::MAX) {
            log(conn, LVL_CRIT, format!("Unexpected multiple definition of {name}").as_bytes());
            return DB_BAD_SCHEMA;
        }
        return DB_SUCCESS;
    }
    let table = row.first().cloned().flatten();
    log(conn, LVL_FULL, &cat!(format!("Trigger {name} exists and is defined on ").as_bytes(),
        table.clone().unwrap_or_else(|| b"<null>".to_vec())));
    let t = table.unwrap_or_default();
    let mut rc = match arg {
        None => if t.is_empty() { DB_BAD_SCHEMA } else { DB_SUCCESS },
        Some(a) if a.as_bytes() != t.as_slice() => {
            log(conn, LVL_CRIT, &cat!(format!("Trigger {name} is on wrong table: expected {a}, got ").as_bytes(), t));
            DB_BAD_SCHEMA
        }
        Some(_) => DB_SUCCESS,
    };
    if let Ok(Some(_)) = res.next_record(&l, usize::MAX) {
        log(conn, LVL_CRIT, &cat!(format!("Unexpected multiple definition of {name} on ").as_bytes(), t));
        rc = DB_BAD_SCHEMA;
    }
    rc
}

/// check_functions_version
fn check_functions_version(conn: &mut Conn, report_only: bool) -> i32 {
    let then = if report_only { "Reports output might be incorrect" } else {
        "Existing functions will be dropped and re-created"
    };
    match get_var(conn, VERSION_VAR_FUNC) {
        Ok(v) => {
            if v != FUNCTIONSET_VERSION.as_bytes() {
                log(conn, LVL_MAJOR, &cat!(b"Wrong functions version (in DB: ", v,
                    format!(", expected: {FUNCTIONSET_VERSION}). {then}.")));
                return DB_BAD_SCHEMA;
            }
            log(conn, LVL_FULL, &cat!(b"Functions version is up-to-date (", v, b")"));
            0
        }
        Err(DB_NOT_EXISTS) => {
            log(conn, LVL_MAJOR, format!("No function versioning (expected: {FUNCTIONSET_VERSION}). {then}.").as_bytes());
            DB_BAD_SCHEMA
        }
        Err(rc) => {
            log(conn, LVL_CRIT, &cat!(b"Error getting functions version: ", conn.error()));
            rc
        }
    }
}

/// acct_table: the table accounting reads (ENTRIES, or ANNEX_INFO)
fn acct_table(s: &Schema) -> &'static str {
    let (mut main, mut annex) = (false, false);
    let mut cookie = -1;
    while let Some(i) = s.attr_index_iter(0, &mut cookie) {
        if s.is_acct_field(i) || s.is_acct_pk(i) {
            if is_annex_field(i) {
                annex = true;
            } else if is_main_field(i) {
                main = true;
            } else {
                panic!("Accounting field not in ENTRIES or ANNEX_INFO table");
            }
        }
    }
    match (main, annex) {
        (true, true) => panic!("Accounting info is on several tables (unsupported)"),
        (false, true) => ANNEX_TABLE,
        _ => MAIN_TABLE,
    }
}

/// ListMgr_Init. On success, the schema (its accounting masks) is as the
/// checks left it.
pub fn init(cfg: &LmgrConfig, schema: &mut Schema, log_state: &LogState, flags: u32) -> i32 {
    let (default_uid, default_gid) = init_default_ids(log_state, schema.uid_gid_as_numbers);
    let report_only = flags & LIF_REPORT_ONLY != 0;
    let acct = cfg.acct && !schema.acct_disabled;
    let acct_src = if acct { acct_table(schema) } else { MAIN_TABLE };
    let mut conn = match Conn::connect(cfg, log_state) {
        Ok(c) => c,
        Err(rc) => return rc,
    };
    log(&conn, LVL_DEBUG, b"Checking database schema");
    let create_all_functions = check_functions_version(&mut conn, report_only) != DB_SUCCESS;
    let mut ck = Checker { s: schema, cfg, report_only, alter_db: flags & LIF_ALTER_DB != 0,
                           no_display: flags & LIF_ALTER_NODISP != 0, acct, acct_src, default_uid, default_gid };
    let mut create_all_triggers = ck.check_triggers_version(&mut conn) != DB_SUCCESS;
    // o_list[]
    let mut objects: Vec<(Obj, &str)> = vec![(Obj::Table, VAR_TABLE), (Obj::Table, MAIN_TABLE),
        (Obj::Table, DNAMES_TABLE), (Obj::Table, ANNEX_TABLE), (Obj::Function, SZRANGE_FUNC), (Obj::Table, ACCT_TABLE)];
    if cfg!(feature = "lustre") {
        objects.extend([(Obj::Table, STRIPE_INFO_TABLE), (Obj::Table, STRIPE_ITEMS_TABLE)]);
    }
    objects.extend([(Obj::Table, SOFT_RM_TABLE), (Obj::Trigger, ACCT_TRIGGER_INSERT),
        (Obj::Trigger, ACCT_TRIGGER_DELETE), (Obj::Trigger, ACCT_TRIGGER_UPDATE), (Obj::Function, ONE_PATH_FUNC),
        (Obj::Function, THIS_PATH_FUNC)]);
    for (kind, name) in objects {
        if report_only && kind == Obj::Trigger {
            continue;
        }
        let rc = if (kind == Obj::Trigger && create_all_triggers) || (kind == Obj::Function && create_all_functions) {
            DB_NOT_EXISTS
        } else {
            match (kind, name) {
                (Obj::Table, VAR_TABLE) => ck.check_vars(&mut conn),
                (Obj::Table, MAIN_TABLE) => ck.check_main(&mut conn),
                (Obj::Table, DNAMES_TABLE) => ck.check_dnames(&mut conn),
                (Obj::Table, ANNEX_TABLE) => ck.check_annex(&mut conn),
                (Obj::Table, ACCT_TABLE) => ck.check_acct(&mut conn, &mut create_all_triggers),
                (Obj::Table, SOFT_RM_TABLE) => ck.check_softrm(&mut conn),
                (Obj::Table, STRIPE_INFO_TABLE) => ck.check_stripe_info(&mut conn),
                (Obj::Table, STRIPE_ITEMS_TABLE) => ck.check_stripe_items(&mut conn),
                (Obj::Trigger, t) => ck.check_trigger(&mut conn, t),
                (_, f) => check_component(&mut conn, Obj::Function, f, None),
            }
        };
        match rc {
            DB_SUCCESS => {}
            DB_NOT_EXISTS => {
                if report_only {
                    log(&conn, LVL_MAJOR, format!("WARNING: {} {name} does not exist", kind.name()).as_bytes());
                } else {
                    log(&conn, LVL_EVENT, format!("{} {name} does not exist (or wrong version): creating it.",
                        kind.name()).as_bytes());
                    let rc = match (kind, name) {
                        (Obj::Table, VAR_TABLE) => ck.create_vars(&mut conn),
                        (Obj::Table, MAIN_TABLE) => ck.create_main(&mut conn),
                        (Obj::Table, DNAMES_TABLE) => ck.create_dnames(&mut conn),
                        (Obj::Table, ANNEX_TABLE) => ck.create_annex(&mut conn),
                        (Obj::Table, ACCT_TABLE) => ck.create_acct(&mut conn),
                        (Obj::Table, SOFT_RM_TABLE) => ck.create_softrm(&mut conn),
                        (Obj::Table, STRIPE_INFO_TABLE) => ck.create_stripe_info(&mut conn),
                        (Obj::Table, STRIPE_ITEMS_TABLE) => ck.create_stripe_items(&mut conn),
                        (Obj::Trigger, ACCT_TRIGGER_INSERT) => ck.create_trig_insert(&mut conn),
                        (Obj::Trigger, ACCT_TRIGGER_DELETE) => ck.create_trig_delete(&mut conn),
                        (Obj::Trigger, _) => ck.create_trig_update(&mut conn),
                        (_, SZRANGE_FUNC) => ck.create_func_szrange(&mut conn),
                        (_, ONE_PATH_FUNC) => ck.create_func_onepath(&mut conn),
                        (_, _) => ck.create_func_thispath(&mut conn),
                    };
                    if rc != DB_SUCCESS {
                        return rc;
                    }
                }
            }
            DB_NEED_ALTER => {
                if report_only {
                    log(&conn, LVL_MAJOR, format!("WARNING: ALTER required on {} {name}", kind.name()).as_bytes());
                } else {
                    return rc;
                }
            }
            rc => return rc,
        }
    }
    if create_all_triggers && !report_only {
        if let Err(rc) = set_var(&mut conn, VERSION_VAR_TRIG, TRIGGERSET_VERSION.as_bytes()) {
            log(&conn, LVL_CRIT, &cat!(b"Failed to set triggers version: ", conn.error()));
            return rc;
        }
    }
    if create_all_functions && !report_only {
        if let Err(rc) = set_var(&mut conn, VERSION_VAR_FUNC, FUNCTIONSET_VERSION.as_bytes()) {
            // (C's message says triggers here too)
            log(&conn, LVL_CRIT, &cat!(b"Failed to set triggers version: ", conn.error()));
            return rc;
        }
    }
    DB_SUCCESS
}

/// ListMgr_Init(LIF_REPORT_ONLY), for the read-only tools
pub fn init_report_only(cfg: &LmgrConfig, schema: &mut Schema, log_state: &LogState) -> i32 {
    init(cfg, schema, log_state, LIF_REPORT_ONLY)
}

/// init_default_field_values: with numeric uids, the default owner and
/// group are nobody's (65534 when they cannot be resolved).
fn init_default_ids(log: &LogState, numbers: bool) -> (i64, i64) {
    if !numbers {
        return (0, 0);
    }
    let lookup = |user: bool, name: &str| -> Option<i64> {
        let n = std::ffi::CString::new(name).expect("no NUL");
        let mut buf = vec![0 as libc::c_char; 4096];
        // SAFETY: valid pointers and buffer length.
        unsafe {
            if user {
                let mut pw: libc::passwd = std::mem::zeroed();
                let mut r: *mut libc::passwd = std::ptr::null_mut();
                (libc::getpwnam_r(n.as_ptr(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut r) == 0 && !r.is_null())
                    .then_some(pw.pw_uid as i64)
            } else {
                let mut gr: libc::group = std::mem::zeroed();
                let mut r: *mut libc::group = std::ptr::null_mut();
                (libc::getgrnam_r(n.as_ptr(), &mut gr, buf.as_mut_ptr(), buf.len(), &mut r) == 0 && !r.is_null())
                    .then_some(gr.gr_gid as i64)
            }
        }
    };
    let uid = lookup(true, "nobody").unwrap_or_else(|| {
        logs::display(log, LVL_MAJOR, LISTMGR_TAG, b"Warning: couldn't resolve uid for user 'nobody'");
        65534
    });
    let gid = lookup(false, "nobody").or_else(|| lookup(false, "nogroup")).unwrap_or_else(|| {
        logs::display(log, LVL_MAJOR, LISTMGR_TAG, b"Warning: couldn't resolve gid for group 'nogroup' or 'nobody'");
        65534
    });
    (uid, gid)
}
