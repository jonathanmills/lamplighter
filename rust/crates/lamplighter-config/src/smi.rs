// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/common/rbh_modules.c,
// src/policies/status_manager.c and the module descriptors in
// src/modules/ (Copyright (C) CEA/DAM, CeCILL-C).

//! Engine modules and status manager instances.
//!
//! The C tools dlopen `librbh_mod_<name>.so` to find a module's status
//! manager and actions. The Rust tools know the modules of their build
//! from built-in tables (decided 2026-11-28, doc/RUST-PLAN.md): those are
//! part of the program (from 1.4.0 there are no module files), and any
//! other module is reported as C reported one that is not installed
//! (dlerror's text included). A third-party module is not supported.

use crate::attrs::{mask, AttrMask, ATTR_INDEX_MODE};
// used by the Lustre/HSM modules' masks
#[allow(unused_imports)]
use crate::attrs::{ATTR_INDEX_FULLPATH, ATTR_INDEX_LAST_MOD, ATTR_INDEX_NAME, ATTR_INDEX_SIZE, ATTR_INDEX_TYPE};
use crate::cat;
use crate::cvt::eq_nocase;
use crate::logs::{self, LogState, LVL_CRIT, LVL_DEBUG};

/// cfg_param_type: how a status manager attribute is read in criteria.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CritType {
    String,
    Size,
    Int,
    Int64,
    Float,
    Bool,
    Duration,
    Type,
}

/// db_type_e: how the list manager stores a value
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DbType {
    Id,
    StripeInfo,
    StripeItems,
    Text,
    Int,
    Uint,
    Short,
    Ushort,
    Bigint,
    Biguint,
    Bool,
    EnumFtype,
    UidGid,
}

/// sm_info_def_t (user name, short DB name, DB type and size, criteria
/// type; every default is 0, false or NULL)
#[derive(Debug)]
pub struct InfoDef {
    pub user_name: &'static str,
    pub db_name: &'static str,
    pub db_type: DbType,
    pub db_size: u32,
    pub crit_type: CritType,
}

pub const SM_SHARED: u32 = 1 << 0;
pub const SM_DELETED: u32 = 1 << 1;
pub const SM_MULTI_ACTION: u32 = 1 << 2;

/// Which configuration block a status manager reads (its cfg_funcs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmConfigKind {
    None,
    Modeguard,
    Lhsm,
    /// backup.c, as librbh_mod_backup or librbh_mod_shook
    Backup,
}

/// status_manager_t, as far as configuration needs it.
#[derive(Debug)]
pub struct StatusManager {
    pub name: &'static str,
    pub flags: u32,
    pub statuses: &'static [&'static str],
    pub info: &'static [InfoDef],
    /// check_action_name (strcasecmp against these), or None
    pub actions: Option<&'static [&'static str]>,
    /// generic masks (SMI_MASK(0), GENERIC_INFO_BIT(n)) of the attributes
    /// it needs, and of those that decide and fill the SOFTRM table
    pub needs_cached: AttrMask,
    pub needs_fresh: AttrMask,
    pub softrm_filter: AttrMask,
    pub softrm_table: AttrMask,
    pub config: SmConfigKind,
}

/// A module: what its library exports.
#[derive(Debug)]
pub struct Module {
    /// the library name: librbh_mod_<file>.so
    pub file: &'static str,
    /// mod_get_name() (None: the symbol is missing and loading fails)
    pub name: Option<&'static str>,
    pub sm: Option<&'static StatusManager>,
    /// mod_get_action exists; these names (strcmp) return a function
    pub actions: Option<&'static [&'static str]>,
    /// mod_get_scheduler exists; these names return a scheduler
    pub schedulers: Option<&'static [&'static str]>,
}

const NONE: AttrMask = AttrMask::NULL;

const fn m(std: u32, status: u32, sm_info: u64) -> AttrMask {
    AttrMask { std, status, sm_info }
}

const fn info(user_name: &'static str, db_name: &'static str, db_type: DbType, db_size: u32, crit_type: CritType)
    -> InfoDef {
    InfoDef { user_name, db_name, db_type, db_size, crit_type }
}

// --- the modules (src/modules/*.c) ---------------------------------------------

static BASIC_SM: StatusManager = StatusManager {
    name: "basic", flags: 0, statuses: &["ok", "failed"], info: &[], actions: None,
    needs_cached: NONE, needs_fresh: NONE, softrm_filter: NONE, softrm_table: NONE, config: SmConfigKind::None,
};

static ALERTER_SM: StatusManager = StatusManager {
    name: "alerter", flags: 0, statuses: &["clear", "alert"],
    info: &[info("last_check", "lstchk", DbType::Uint, 0, CritType::Duration), info("last_alert", "lstalrt", DbType::Uint, 0, CritType::Duration)],
    actions: None,
    needs_cached: NONE, needs_fresh: NONE, softrm_filter: NONE, softrm_table: NONE, config: SmConfigKind::None,
};

static CHECKER_SM: StatusManager = StatusManager {
    name: "checker", flags: 0, statuses: &["ok", "failed"],
    info: &[info("last_check", "lstchk", DbType::Uint, 0, CritType::Duration), info("last_success", "lstsuc", DbType::Uint, 0, CritType::Duration),
            info("output", "out", DbType::Text, 255, CritType::String)],
    actions: None,
    needs_cached: NONE, needs_fresh: NONE, softrm_filter: NONE, softrm_table: NONE, config: SmConfigKind::None,
};

static MODEGUARD_SM: StatusManager = StatusManager {
    name: "modeguard", flags: 0, statuses: &["ok", "invalid"], info: &[], actions: None,
    needs_cached: NONE, needs_fresh: m(mask(ATTR_INDEX_MODE), 0, 0), softrm_filter: NONE, softrm_table: NONE,
    config: SmConfigKind::Modeguard,
};

#[cfg(feature = "lhsm")]
static LHSM_SM: StatusManager = StatusManager {
    name: "lhsm", flags: SM_SHARED | SM_DELETED | SM_MULTI_ACTION,
    statuses: &["new", "modified", "retrieving", "archiving", "synchro", "released"],
    info: &[info("archive_id", "archid", DbType::Uint, 0, CritType::Int), info("no_release", "norels", DbType::Bool, 0, CritType::Bool),
            info("no_archive", "noarch", DbType::Bool, 0, CritType::Bool), info("last_archive", "lstarc", DbType::Uint, 0, CritType::Duration),
            info("last_restore", "lstrst", DbType::Uint, 0, CritType::Duration), info("uuid", "uuid", DbType::Text, 36, CritType::String)],
    actions: Some(&["archive", "release", "removed", "deleted"]),
    needs_cached: m(mask(ATTR_INDEX_TYPE), 1, 0),
    needs_fresh: NONE,
    softrm_filter: m(mask(ATTR_INDEX_TYPE), 1, 0),
    // archive_id (info 0) and uuid (info 5)
    softrm_table: m(0, 1, (1 << 0) | (1 << 5)),
    config: SmConfigKind::Lhsm,
};

/// backup.c, built as librbh_mod_backup (HSM_LITE) and librbh_mod_shook
/// (which also needs the name to recognise shook's special files)
#[allow(unused_macros)]
macro_rules! backup_sm {
    ($name:expr, $actions:expr, $filter_std:expr) => {
        StatusManager {
            name: $name, flags: SM_SHARED | SM_DELETED | SM_MULTI_ACTION,
            statuses: &["new", "modified", "retrieving", "archiving", "synchro", "released", "release_pending"],
            info: &[info("backend_path", "bkpath", DbType::Text, 4095, CritType::String), info("last_archive", "lstarc", DbType::Uint, 0, CritType::Duration)],
            actions: Some($actions),
            needs_cached: m(mask(ATTR_INDEX_TYPE) | mask(ATTR_INDEX_FULLPATH), 0, 1 << 0),
            needs_fresh: m(mask(ATTR_INDEX_LAST_MOD) | mask(ATTR_INDEX_SIZE), 0, 0),
            softrm_filter: m($filter_std, 1, 0),
            softrm_table: m(mask(ATTR_INDEX_TYPE) | mask(ATTR_INDEX_FULLPATH) | mask(ATTR_INDEX_SIZE)
                            | mask(ATTR_INDEX_LAST_MOD), 1, 1 << 0),
            config: SmConfigKind::Backup,
        }
    };
}

#[cfg(all(feature = "lustre", feature = "fid"))]
static BACKUP_SM: StatusManager = backup_sm!("backup", &["archive", "removed", "deleted"], mask(ATTR_INDEX_TYPE));

#[cfg(feature = "shook")]
static SHOOK_SM: StatusManager = backup_sm!("shook", &["archive", "release", "removed", "deleted"],
                                            mask(ATTR_INDEX_TYPE) | mask(ATTR_INDEX_NAME));

#[cfg(feature = "shook_lhsmify")]
const SHOOK_ACTIONS: &[&str] = &["shook.release", "shook.recover", "shook.release_lhsmify", "shook.lhsmify"];
#[cfg(all(feature = "shook", not(feature = "shook_lhsmify")))]
const SHOOK_ACTIONS: &[&str] = &["shook.release", "shook.recover"];

/// The modules this build installs (src/modules/Makefile.am).
pub static MODULES: &[Module] = &[
    Module {
        file: "common", name: Some("common"), sm: None,
        actions: Some(&["common.unlink", "common.rmdir", "common.log", "common.copy", "common.sendfile",
                        "common.gzip", "common.move"]),
        schedulers: Some(&["common.max_per_run", "common.rate_limit"]),
    },
    Module { file: "alerter", name: Some("alerter"), sm: Some(&ALERTER_SM), actions: Some(&["alerter.alert"]), schedulers: None },
    Module { file: "checker", name: Some("checker"), sm: Some(&CHECKER_SM), actions: Some(&[]), schedulers: None },
    Module { file: "basic", name: Some("basic"), sm: Some(&BASIC_SM), actions: None, schedulers: None },
    Module {
        file: "modeguard", name: Some("modeguard"), sm: Some(&MODEGUARD_SM),
        actions: Some(&["modeguard.enforce_mode"]), schedulers: None,
    },
    // test_sched.c has no mod_get_name: this module never loads
    Module { file: "test", name: None, sm: None, actions: None, schedulers: Some(&["test.sleeper"]) },
    #[cfg(feature = "lhsm")]
    Module {
        file: "lhsm", name: Some("lhsm"), sm: Some(&LHSM_SM),
        actions: Some(&["lhsm.archive", "lhsm.release", "lhsm.hsm_remove", "lhsm.remove"]), schedulers: None,
    },
    #[cfg(all(feature = "lustre", feature = "fid"))]
    Module { file: "backup", name: Some("backup"), sm: Some(&BACKUP_SM), actions: Some(&[]), schedulers: None },
    #[cfg(feature = "shook")]
    Module { file: "shook", name: Some("shook"), sm: Some(&SHOOK_SM), actions: Some(SHOOK_ACTIONS), schedulers: None },
];

// --- finding module files as the dynamic loader does ----------------------------

/// MAX_MOD_NAMELEN
const MAX_MOD_NAMELEN: usize = 128;
const MODULE_TAG: &str = "mod_mgt";

/// module_fullname_build: "librbh_mod_<name>.so", lower case, as snprintf
/// with MAX_MOD_NAMELEN - 1 writes it; None when it is too long.
fn fullname(name: &[u8]) -> Option<Vec<u8>> {
    let full = cat!(b"librbh_mod_", name, b".so");
    if full.len() >= MAX_MOD_NAMELEN {
        return None;
    }
    let mut out = full;
    out.truncate(MAX_MOD_NAMELEN - 2);
    // tolower in the C locale
    Some(out.iter().map(|c| c.to_ascii_lowercase()).collect())
}

/// The directories ld.so searches for a name without '/': LD_LIBRARY_PATH,
/// the executable's RUNPATH (the engine's module directory), the system
/// directories.
fn search_dirs() -> Vec<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    let mut dirs = Vec::new();
    if let Some(p) = std::env::var_os("LD_LIBRARY_PATH") {
        for d in p.as_bytes().split(|&c| c == b':' || c == b';') {
            let mut d = if d.is_empty() { b".".to_vec() } else { d.to_vec() };
            if d.len() > 1 && d.last() == Some(&b'/') {
                d.pop();
            }
            dirs.push(d);
        }
    }
    if let Some(runpath) = option_env!("LAMPLIGHTER_PKGLIBDIR") {
        if !runpath.is_empty() {
            dirs.push(runpath.as_bytes().to_vec());
        }
    }
    for d in ["/lib64", "/usr/lib64"] {
        dirs.push(d.as_bytes().to_vec());
    }
    dirs
}

/// Where dlopen() would find this file (its l_name), or None.
fn locate(file: &[u8]) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    let exists = |p: &[u8]| std::path::Path::new(std::ffi::OsStr::from_bytes(p)).is_file();
    if file.contains(&b'/') {
        return if exists(file) { Some(file.to_vec()) } else { None };
    }
    search_dirs().into_iter().map(|d| cat!(d, b"/", file)).find(|p| exists(p))
}

// --- status manager instances ------------------------------------------------------

/// sm_instance_t
#[derive(Clone, Debug)]
pub struct Smi {
    pub instance_name: Vec<u8>,
    pub db_field: Vec<u8>,
    pub user_name: Vec<u8>,
    pub sm: &'static StatusManager,
    pub smi_index: u32,
    pub sm_info_offset: u32,
    /// the masks smi_update_masks() translates, once all instances exist
    pub status_mask_fresh: AttrMask,
    pub status_mask_cached: AttrMask,
    pub softrm_filter_mask: AttrMask,
    pub softrm_table_mask: AttrMask,
}

impl Smi {
    /// actual_mask: a status manager's generic mask, for this instance
    fn actual_mask(&self, mut mask: AttrMask) -> AttrMask {
        let range = if self.sm.info.is_empty() { 0 } else { (1u64 << self.sm.info.len()) - 1 };
        let gen_info = mask.sm_info & range;
        let gen_status = mask.status & 1;
        mask.sm_info &= !gen_info;
        mask.status &= !gen_status;
        if gen_info != 0 {
            mask.sm_info |= gen_info << self.sm_info_offset;
        }
        if gen_status != 0 {
            mask.status |= 1 << self.smi_index;
        }
        mask
    }
}

/// struct _sm_attr_info
#[derive(Clone, Debug)]
pub struct SmAttrInfo {
    pub db_attr_name: Vec<u8>,
    pub user_attr_name: Vec<u8>,
    pub def: &'static InfoDef,
    pub smi: u32,
}

/// The process-wide state of rbh_modules.c and status_manager.c: loaded
/// modules, status manager instances, their attributes.
#[derive(Clone, Debug, Default)]
pub struct Registry {
    loaded: Vec<&'static Module>,
    pub instances: Vec<Smi>,
    pub attrs: Vec<SmAttrInfo>,
}

/// The attribute a name designates (sm_attr_get with no attribute set).
#[derive(Clone, Copy, Debug)]
pub enum SmAttr {
    Status { smi: u32 },
    Info { smi: u32, def: &'static InfoDef, index: u32 },
}

impl SmAttr {
    /// The attribute index (ATTR_INDEX_FLG_STATUS or _SMINFO, plus the index)
    pub fn index(&self) -> u32 {
        match self {
            SmAttr::Status { smi } => crate::attrs::ATTR_INDEX_FLG_STATUS | smi,
            SmAttr::Info { index, .. } => crate::attrs::ATTR_INDEX_FLG_SMINFO | index,
        }
    }
    pub fn crit_type(&self) -> CritType {
        match self {
            SmAttr::Status { .. } => CritType::String,
            SmAttr::Info { def, .. } => def.crit_type,
        }
    }
}

impl Registry {
    /// module_load: find the file, "dlopen" it, check its symbols.
    fn load(&mut self, log: &LogState, name: &[u8]) -> Option<&'static Module> {
        let file = fullname(name)?;
        // a module of this build is part of the program (1.4.0: there are
        // no module files); any other is reported as C reported a module
        // file that is not installed. Its path, in the messages, is where
        // the loader would find the file if there is one (the C build's,
        // in the side-by-side tests), else the engine's module directory.
        let Some(m) = MODULES.iter().find(|m| fullname(m.file.as_bytes()).as_deref() == Some(&file[..])) else {
            logs::display(log, LVL_CRIT, MODULE_TAG, &cat!(b"Cannot dlopen() '", file, b"': ", file,
                b": cannot open shared object file: No such file or directory"));
            return None;
        };
        let path = locate(&file).unwrap_or_else(|| match option_env!("LAMPLIGHTER_PKGLIBDIR") {
            Some(d) if !d.is_empty() => cat!(d.as_bytes(), b"/", file),
            _ => file.clone(),
        });
        let missing = |sym: &str| cat!(path, b": undefined symbol: ", sym);
        if m.name.is_none() {
            logs::display(log, LVL_CRIT, MODULE_TAG, &cat!(b"Cannot load mod_get_name from module ", file, b": ",
                missing("mod_get_name")));
            return None;
        }
        for (sym, present) in [("mod_get_status_manager", m.sm.is_some()), ("mod_get_action", m.actions.is_some()),
                               ("mod_get_scheduler", m.schedulers.is_some())] {
            if !present {
                logs::display(log, LVL_DEBUG, MODULE_TAG, &cat!(b"Module '", file, b"': optional symbol '", sym,
                    b"' not found: ", missing(sym)));
            }
        }
        logs::display(log, LVL_DEBUG, MODULE_TAG, &cat!(b"Successfully loaded module '", m.name.unwrap(), b"'"));
        self.loaded.insert(0, m);
        Some(m)
    }

    /// module_get: a loaded module (by its name), else load it.
    fn module_get(&mut self, log: &LogState, name: &[u8]) -> Option<&'static Module> {
        let name = crate::lexer::cstr(name);
        if let Some(m) = self.loaded.iter().find(|m| eq_nocase(m.name.unwrap().as_bytes(), name)) {
            return Some(m);
        }
        self.load(log, name)
    }

    /// module_get_action: is "<module>.<action>" a known function?
    pub fn action_exists(&mut self, log: &LogState, name: &[u8]) -> bool {
        let Some(dot) = name.iter().position(|&c| c == b'.') else { return false };
        match self.module_get(log, &name[..dot]) {
            Some(Module { actions: Some(a), .. }) => a.iter().any(|x| x.as_bytes() == name),
            _ => false,
        }
    }

    /// module_get_scheduler: is "<module>.<scheduler>" a known scheduler?
    pub fn scheduler_exists(&mut self, log: &LogState, name: &[u8]) -> bool {
        let Some(dot) = name.iter().position(|&c| c == b'.') else { return false };
        match self.module_get(log, &name[..dot]) {
            Some(Module { schedulers: Some(a), .. }) => a.iter().any(|x| x.as_bytes() == name),
            _ => false,
        }
    }

    /// create_sm_instance: the instance index, or None when the status
    /// manager cannot be loaded or does not fit.
    pub fn create_instance(&mut self, log: &LogState, pol_name: &[u8], sm_name: &[u8]) -> Option<u32> {
        let sm = self.module_get(log, sm_name)?.sm?;
        let shared = sm.flags & SM_SHARED != 0;
        if let Some(i) = self.instances.iter().find(|i| {
            eq_nocase(i.sm.name.as_bytes(), sm_name) && (shared || eq_nocase(&i.instance_name, pol_name))
        }) {
            return Some(i.smi_index);
        }
        let count = self.instances.len() as u32;
        let instance_name = if shared { sm.name.as_bytes().to_vec() } else { pol_name.to_vec() };
        if count + 1 >= 32 {
            logs::display(log, LVL_CRIT, "smi_create", b"Too many status managers: max 32 supported");
            return None;
        }
        if self.attrs.len() + sm.info.len() >= 64 {
            logs::display(log, LVL_CRIT, "smi_create", b"Too many policy-specific attributes: max 64 supported");
            return None;
        }
        // (C grew its attribute array with realloc(ptr, total * size): with
        // a total still 0 after the first instance, glibc freed the array
        // and returned NULL, so a second status manager without attributes,
        // such as a second `basic` policy, could not be created: "Could not
        // load status manager". Fixed.)
        let offset = if count == 0 { 0 } else { self.attrs.len() as u32 };
        for def in sm.info {
            self.attrs.push(SmAttrInfo {
                db_attr_name: cat!(instance_name, b"_", def.db_name),
                user_attr_name: cat!(instance_name, b".", def.user_name),
                def,
                smi: count,
            });
        }
        self.instances.push(Smi {
            db_field: cat!(instance_name, b"_status"),
            user_name: cat!(instance_name, b".status"),
            instance_name,
            sm,
            smi_index: count,
            sm_info_offset: offset,
            status_mask_fresh: AttrMask::NULL,
            status_mask_cached: AttrMask::NULL,
            softrm_filter_mask: AttrMask::NULL,
            softrm_table_mask: AttrMask::NULL,
        });
        Some(count)
    }

    /// smi_update_masks: once all instances exist
    pub fn update_masks(&mut self) {
        for i in self.instances.iter_mut() {
            i.status_mask_fresh = i.actual_mask(i.sm.needs_fresh);
            i.status_mask_cached = i.actual_mask(i.sm.needs_cached);
            if i.sm.flags & SM_DELETED != 0 {
                i.softrm_table_mask = i.actual_mask(i.sm.softrm_table);
                i.softrm_filter_mask = i.actual_mask(i.sm.softrm_filter);
            }
        }
    }

    pub fn smi(&self, index: u32) -> &Smi {
        &self.instances[index as usize]
    }

    /// smi_by_name (strcmp)
    pub fn by_name(&self, name: &[u8]) -> Option<&Smi> {
        self.instances.iter().find(|i| i.instance_name == name)
    }

    /// sm_attr_get(smi, NULL, name, ...): the attribute a criteria or sort
    /// attribute name designates, in the context of an instance (or none).
    /// Logs like C when "<instance>." names an unknown instance.
    pub fn attr_get(&self, log: &LogState, smi: Option<u32>, name: &[u8]) -> Option<SmAttr> {
        let name = crate::lexer::cstr(name);
        let (smi, attr) = match name.iter().position(|&c| c == b'.') {
            None => (self.smi(smi?), name),
            Some(dot) => match self.by_name(&name[..dot]) {
                Some(s) => (s, &name[dot + 1..]),
                None => {
                    logs::display(log, LVL_CRIT, "sm_attr_get", &cat!(b"ERROR: unknown status manager '", &name[..dot],
                        b"' in parameter '", name, b"'"));
                    return None;
                }
            },
        };
        if eq_nocase(attr, b"status") {
            return Some(SmAttr::Status { smi: smi.smi_index });
        }
        smi.sm.info.iter().enumerate().find(|(_, d)| eq_nocase(attr, d.user_name.as_bytes())).map(|(i, def)| {
            SmAttr::Info { smi: smi.smi_index, def, index: smi.sm_info_offset + i as u32 }
        })
    }
}

impl StatusManager {
    /// get_status_str (strcmp; never an empty string)
    pub fn status(&self, s: &[u8]) -> Option<&'static str> {
        if s.is_empty() {
            return None;
        }
        self.statuses.iter().copied().find(|x| x.as_bytes() == s)
    }

    /// allowed_status_str
    pub fn allowed(&self) -> Vec<u8> {
        let mut out = b"\"\"(empty)".to_vec();
        for s in self.statuses {
            out.push(b',');
            out.extend_from_slice(s.as_bytes());
        }
        out
    }

    /// smi_support_action (check_action_name)
    pub fn supports_action(&self, name: &[u8]) -> bool {
        self.actions.map_or(false, |a| a.iter().any(|x| eq_nocase(x.as_bytes(), name)))
    }
}
