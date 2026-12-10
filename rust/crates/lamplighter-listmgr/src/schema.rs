// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/include/db_schema.def (as
// scripts/type_gen.pl generates field_infos[]), src/list_mgr/
// listmgr_common.[ch] and listmgr_internal.h (Copyright (C) CEA/DAM,
// CeCILL-C).

//! The database schema the list manager expects: entry attributes and
//! their columns, which table each lives in (`init_attrset_masks`), the
//! status and status manager columns of the configured policies, and the
//! SQL types the schema checks compare.

use lamplighter_config::attrs::*;
use lamplighter_config::smi::{DbType, Registry, SM_DELETED};

// field flags (rbh_types.h)
pub const INIT_ONLY: u32 = 0x0000_0001;
pub const ANNEX_INFO: u32 = 0x0000_0002;
pub const FREQ_ACCESS: u32 = 0x0000_0004;
pub const REMOVED: u32 = 0x0000_0008;
pub const SEPD_LIST: u32 = 0x0000_0010;
pub const DNAMES: u32 = 0x0100_0000;
pub const FUNC_ATTR: u32 = 0x0200_0000;
pub const GENERATED: u32 = 0x1000_0000;
pub const INDEXED: u32 = 0x2000_0000;
pub const DIR_ATTR: u32 = 0x4000_0000;
pub const SLINK_ATTR: u32 = 0x8000_0000;

/// field_info_t
pub struct FieldInfo {
    pub name: &'static str,
    pub db_type: DbType,
    /// db_type_size (-1 when unused)
    pub size: i32,
    pub flags: u32,
    /// the attribute a generated or directory attribute is built from
    pub gen_index: i32,
}

const fn f(name: &'static str, db_type: DbType, size: i32, flags: u32, gen_index: i32) -> FieldInfo {
    FieldInfo { name, db_type, size, flags, gen_index }
}

/// RBH_NAME_MAX - 1, RBH_PATH_MAX - 1
const NAME: i32 = 255;
const PATH: i32 = 4095;

/// field_infos[], in attribute index order (the same in every build).
pub static FIELD_INFOS: [FieldInfo; 27] = [
    f("parent_id", DbType::Id, -1, FREQ_ACCESS | INDEXED | DNAMES, -1),
    f("name", DbType::Text, NAME, FREQ_ACCESS | DNAMES, -1),
    f("path_update", DbType::Uint, -1, FREQ_ACCESS | DNAMES, -1),
    f("fullpath", DbType::Text, PATH, FUNC_ATTR | DNAMES, -1),
    f("depth", DbType::Uint, -1, GENERATED, ATTR_INDEX_FULLPATH as i32),
    f("dircount", DbType::Uint, -1, DIR_ATTR, ATTR_INDEX_TYPE as i32),
    f("avgsize", DbType::Biguint, -1, DIR_ATTR, ATTR_INDEX_TYPE as i32),
    f("uid", DbType::UidGid, -1, FREQ_ACCESS, -1),
    f("gid", DbType::UidGid, -1, FREQ_ACCESS, -1),
    f("projid", DbType::Uint, -1, FREQ_ACCESS, -1),
    f("size", DbType::Biguint, -1, FREQ_ACCESS, -1),
    f("blocks", DbType::Biguint, -1, FREQ_ACCESS, -1),
    f("creation_time", DbType::Uint, -1, FREQ_ACCESS, -1),
    f("last_access", DbType::Uint, -1, FREQ_ACCESS, -1),
    f("last_mod", DbType::Uint, -1, FREQ_ACCESS, -1),
    f("last_mdchange", DbType::Uint, -1, FREQ_ACCESS, -1),
    f("type", DbType::EnumFtype, 31, FREQ_ACCESS, -1),
    f("mode", DbType::Ushort, -1, FREQ_ACCESS, -1),
    f("nlink", DbType::Uint, -1, FREQ_ACCESS, -1),
    f("md_update", DbType::Uint, -1, FREQ_ACCESS, -1),
    f("invalid", DbType::Bool, -1, FREQ_ACCESS, -1),
    f("fileclass", DbType::Text, 1023, FREQ_ACCESS | SEPD_LIST, -1),
    f("class_update", DbType::Uint, -1, FREQ_ACCESS, -1),
    f("stripe_info", DbType::StripeInfo, -1, INIT_ONLY, -1),
    f("stripe_items", DbType::StripeItems, -1, INIT_ONLY, -1),
    f("link", DbType::Text, PATH, ANNEX_INFO | SLINK_ATTR, -1),
    f("rm_time", DbType::Uint, -1, REMOVED, -1),
];

pub const ATTR_COUNT: u32 = 27;

/// POSIX_ATTR_MASK
pub const POSIX_ATTR_MASK: u32 = mask(ATTR_INDEX_SIZE) | mask(ATTR_INDEX_BLOCKS) | mask(ATTR_INDEX_UID)
    | mask(ATTR_INDEX_GID) | mask(ATTR_INDEX_LAST_ACCESS) | mask(ATTR_INDEX_LAST_MOD) | mask(ATTR_INDEX_TYPE)
    | mask(ATTR_INDEX_MODE) | mask(ATTR_INDEX_NLINK) | mask(ATTR_INDEX_LAST_MDCHANGE);

pub const MAIN_TABLE: &str = "ENTRIES";
pub const DNAMES_TABLE: &str = "NAMES";
pub const ANNEX_TABLE: &str = "ANNEX_INFO";
pub const STRIPE_INFO_TABLE: &str = "STRIPE_INFO";
pub const STRIPE_ITEMS_TABLE: &str = "STRIPE_ITEMS";
pub const SOFT_RM_TABLE: &str = "SOFT_RM";
pub const VAR_TABLE: &str = "VARS";
pub const ACCT_TABLE: &str = "ACCT_STAT";
pub const ACCT_FIELD_COUNT: &str = "count";
pub const SZRANGE_FUNC: &str = "sz_range";
pub const ONE_PATH_FUNC: &str = "one_path";
pub const THIS_PATH_FUNC: &str = "this_path";
/// sz_field[]
pub const SZ_FIELDS: [&str; 10] = ["sz0", "sz1", "sz32", "sz1K", "sz32K", "sz1M", "sz32M", "sz1G", "sz32G", "sz1T"];

/// table_enum
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Table {
    Main,
    Dnames,
    Annex,
    Acct,
    AcctPk,
    AcctVal,
    Softrm,
    /// T_TMP_SOFTRM: the temporary table of a mass soft removal
    TmpSoftrm,
}

impl Table {
    /// table2name
    pub fn name(self) -> &'static str {
        match self {
            Table::Main => MAIN_TABLE,
            Table::Dnames => DNAMES_TABLE,
            Table::Annex => ANNEX_TABLE,
            Table::Acct | Table::AcctPk | Table::AcctVal => ACCT_TABLE,
            Table::Softrm => SOFT_RM_TABLE,
            Table::TmpSoftrm => "",
        }
    }
}

/// The schema of a configuration: the configured status managers and the
/// table masks init_attrset_masks() computes.
pub struct Schema<'a> {
    pub reg: &'a Registry,
    pub uid_gid_as_numbers: bool,
    pub acct_attr_set: AttrMask,
    pub acct_pk_attr_set: AttrMask,
    pub softrm_attr_set: AttrMask,
    /// the C code's lmgr_config.acct, once disable_acct() has run
    pub acct_disabled: bool,
    /// global_config.fs_path and get_root_id(), which full paths are
    /// built from (set by the tool once the filesystem is known)
    pub fs_path: Vec<u8>,
    pub root_id: crate::fsinfo::EntryId,
}

fn is_std(i: u32) -> bool {
    i & ATTR_INDEX_FLG_MASK == 0 && i < ATTR_COUNT
}

fn test_flag(i: u32, flags: u32) -> bool {
    i < ATTR_COUNT && FIELD_INFOS[i as usize].flags & flags != 0
}

/// is_indexed_field
pub fn is_indexed_field(i: u32) -> bool {
    test_flag(i, INDEXED)
}

pub fn is_status_field(i: u32) -> bool {
    i & ATTR_INDEX_FLG_STATUS != 0
}

pub fn is_sm_info_field(i: u32) -> bool {
    i & ATTR_INDEX_FLG_SMINFO != 0
}

pub fn is_read_only_field(i: u32) -> bool {
    i < ATTR_COUNT && test_flag(i, GENERATED | DIR_ATTR | REMOVED | FUNC_ATTR)
}

pub fn is_stripe_field(i: u32) -> bool {
    i < ATTR_COUNT && matches!(FIELD_INFOS[i as usize].db_type, DbType::StripeInfo | DbType::StripeItems)
}

pub fn is_names_field(i: u32) -> bool {
    i < ATTR_COUNT && test_flag(i, DNAMES)
}

pub fn is_main_field(i: u32) -> bool {
    is_status_field(i) || is_sm_info_field(i)
        || (i < ATTR_COUNT && test_flag(i, FREQ_ACCESS) && !is_stripe_field(i) && !is_read_only_field(i)
            && !is_names_field(i))
}

pub fn is_gen_field(i: u32) -> bool {
    i < ATTR_COUNT && test_flag(i, GENERATED)
}

pub fn is_annex_field(i: u32) -> bool {
    i < ATTR_COUNT && test_flag(i, ANNEX_INFO | INIT_ONLY) && !is_stripe_field(i) && !is_read_only_field(i)
        && !is_names_field(i)
}

pub fn is_funcattr(i: u32) -> bool {
    i < ATTR_COUNT && test_flag(i, FUNC_ATTR)
}

pub fn is_dirattr(i: u32) -> bool {
    i < ATTR_COUNT && test_flag(i, DIR_ATTR)
}

/// attr_mask_test_index
pub fn mask_test(m: &AttrMask, i: u32) -> bool {
    if i & ATTR_INDEX_FLG_STATUS != 0 {
        m.status & 1u32.wrapping_shl(i & !ATTR_INDEX_FLG_STATUS) != 0
    } else if i & ATTR_INDEX_FLG_SMINFO != 0 {
        m.sm_info & 1u64.wrapping_shl(i & !ATTR_INDEX_FLG_SMINFO) != 0
    } else {
        m.std & 1u32.wrapping_shl(i) != 0
    }
}

impl<'a> Schema<'a> {
    /// init_attrset_masks (the masks the schema checks use)
    pub fn new(reg: &'a Registry, uid_gid_as_numbers: bool, lustre_projid: bool) -> Schema<'a> {
        let n = reg.instances.len() as u32;
        let mut acct_pk = AttrMask::NULL;
        acct_pk.std |= mask(ATTR_INDEX_UID) | mask(ATTR_INDEX_GID);
        if cfg!(feature = "lustre") && lustre_projid {
            acct_pk.std |= mask(ATTR_INDEX_PROJID);
        }
        acct_pk.std |= mask(ATTR_INDEX_TYPE);
        acct_pk.status |= if n == 0 { 0 } else { ((1u64 << n) - 1) as u32 };
        let mut softrm = AttrMask::std(POSIX_ATTR_MASK | mask(ATTR_INDEX_FULLPATH));
        // sm_softrm_fields()
        for smi in &reg.instances {
            if smi.sm.flags & SM_DELETED != 0 {
                softrm = softrm.or(&smi.softrm_table_mask);
            }
        }
        let mut s = Schema {
            reg,
            uid_gid_as_numbers,
            acct_attr_set: AttrMask::std(mask(ATTR_INDEX_SIZE) | mask(ATTR_INDEX_BLOCKS)),
            acct_pk_attr_set: acct_pk,
            softrm_attr_set: softrm,
            acct_disabled: false,
            fs_path: Vec::new(),
            root_id: Default::default(),
        };
        let mut cookie = -1;
        while let Some(i) = s.attr_index_iter(0, &mut cookie) {
            if test_flag(i, REMOVED) {
                s.softrm_attr_set.set_index(i);
            }
        }
        s
    }

    /// disable_acct (report-only, when there is no ACCT_STAT table)
    pub fn disable_acct(&mut self) {
        self.acct_disabled = true;
        self.acct_pk_attr_set = AttrMask::NULL;
        self.acct_attr_set = AttrMask::NULL;
    }

    pub fn is_acct_field(&self, i: u32) -> bool {
        mask_test(&self.acct_attr_set, i)
    }

    pub fn is_acct_pk(&self, i: u32) -> bool {
        mask_test(&self.acct_pk_attr_set, i)
    }

    pub fn is_softrm_field(&self, i: u32) -> bool {
        mask_test(&self.softrm_attr_set, i)
    }

    /// match_table
    pub fn match_table(&self, t: Table, i: u32) -> bool {
        match t {
            Table::Main => is_main_field(i),
            Table::Dnames => is_names_field(i),
            Table::Annex => is_annex_field(i),
            Table::Softrm | Table::TmpSoftrm => self.is_softrm_field(i),
            Table::Acct => self.is_acct_field(i) || self.is_acct_pk(i),
            Table::AcctPk => self.is_acct_pk(i),
            Table::AcctVal => self.is_acct_field(i),
        }
    }

    /// attr_index_iter: standard attributes, then statuses, then status
    /// manager attributes. `cookie` starts at -1 (or at an index, to go on
    /// after it).
    pub fn attr_index_iter(&self, init: u32, cookie: &mut i64) -> Option<u32> {
        let (n_smi, n_attr) = (self.reg.instances.len() as i64, self.reg.attrs.len() as i64);
        if *cookie == -1 {
            *cookie = init as i64;
        } else {
            *cookie += 1;
        }
        let st = ATTR_INDEX_FLG_STATUS as i64;
        let si = ATTR_INDEX_FLG_SMINFO as i64;
        if *cookie == ATTR_COUNT as i64 {
            if n_smi > 0 {
                *cookie = st;
            } else if n_attr > 0 {
                *cookie = si;
            } else {
                return None;
            }
        } else if *cookie == (st | n_smi) {
            if n_attr > 0 {
                *cookie = si;
            } else {
                return None;
            }
        } else if *cookie == (si | n_attr) {
            return None;
        }
        Some(*cookie as u32)
    }

    /// field_name: the column of an attribute
    pub fn field_name(&self, i: u32) -> String {
        if is_std(i) {
            FIELD_INFOS[i as usize].name.to_string()
        } else if is_status_field(i) {
            String::from_utf8_lossy(&self.reg.smi(i & !ATTR_INDEX_FLG_STATUS).db_field).into_owned()
        } else {
            String::from_utf8_lossy(&self.reg.attrs[(i & !ATTR_INDEX_FLG_SMINFO) as usize].db_attr_name).into_owned()
        }
    }

    /// The SQL type a column must have (append_sql_type, or the status
    /// ENUM).
    pub fn sql_type(&self, i: u32) -> String {
        if is_status_field(i) {
            let sm = self.reg.smi(i & !ATTR_INDEX_FLG_STATUS).sm;
            let values: Vec<String> = sm.statuses.iter().map(|s| format!("'{s}'")).collect();
            return format!("ENUM('', {})", values.join(","));
        }
        if is_sm_info_field(i) {
            let def = self.reg.attrs[(i & !ATTR_INDEX_FLG_SMINFO) as usize].def;
            return self.sql_type_of(def.db_type, def.db_size as i32);
        }
        let fi = &FIELD_INFOS[i as usize];
        self.sql_type_of(fi.db_type, fi.size)
    }

    /// append_sql_type
    pub fn sql_type_of(&self, t: DbType, size: i32) -> String {
        /// MAX_VARBINARY for MySQL >= 5.0.3
        const MAX_VARBINARY: u32 = 65535;
        match t {
            DbType::StripeInfo | DbType::StripeItems => String::new(),
            DbType::Text => {
                if (size as u32) <= MAX_VARBINARY {
                    format!("VARBINARY({})", size as u32)
                } else {
                    "TEXT".to_string()
                }
            }
            DbType::Int => "INT".to_string(),
            DbType::Uint => "INT UNSIGNED".to_string(),
            DbType::Short => "SMALLINT".to_string(),
            DbType::Ushort => "SMALLINT UNSIGNED".to_string(),
            DbType::Bigint => "BIGINT".to_string(),
            DbType::Biguint => "BIGINT UNSIGNED".to_string(),
            DbType::Bool => "BOOLEAN".to_string(),
            DbType::Id => "VARBINARY(64)".to_string(),
            DbType::EnumFtype => "ENUM('symlink', 'dir', 'file', 'chr', 'blk', 'fifo', 'sock')".to_string(),
            DbType::UidGid => {
                if self.uid_gid_as_numbers {
                    "INT".to_string()
                } else {
                    self.sql_type_of(DbType::Text, 128 - 1)
                }
            }
        }
    }
}

/// drop_parenthesis_for: from the first match of `pattern`, drop from its
/// fourth character up to the next ')' (C's offset of 3, whatever the
/// pattern: "ENUM(x)" becomes "ENU").
fn drop_parenthesis_for(s: &mut Vec<u8>, pattern: &[u8]) {
    let lower: Vec<u8> = s.iter().map(|c| c.to_ascii_lowercase()).collect();
    let pat: Vec<u8> = pattern.iter().map(|c| c.to_ascii_lowercase()).collect();
    let Some(w1) = lower.windows(pat.len()).position(|w| w == pat.as_slice()) else { return };
    let start = w1 + 3;
    let Some(rel) = s[start..].iter().position(|&c| c == b')') else { return };
    s.drain(start..=start + rel);
}

/// type_cmp: whether a column's reported type matches the expected one.
pub fn type_matches(db_type: &[u8], expected: &str) -> bool {
    let t = lamplighter_config::cstr(db_type);
    let mut tmp = t[..t.len().min(1023)].to_vec();
    let mut exp = expected.as_bytes()[..expected.len().min(1023)].to_vec();
    drop_parenthesis_for(&mut tmp, b"INT(");
    drop_parenthesis_for(&mut tmp, b"ENUM(");
    drop_parenthesis_for(&mut exp, b"INT(");
    drop_parenthesis_for(&mut exp, b"ENUM(");
    if tmp.eq_ignore_ascii_case(b"TINYINT") && exp == b"BOOLEAN" {
        return true;
    }
    lamplighter_config::cvt::eq_nocase(&tmp, &exp)
}
