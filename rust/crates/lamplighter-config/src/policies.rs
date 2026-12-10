// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/policies/policy_loader.c and the
// placeholder parsing of src/common/param_utils.c (Copyright (C) CEA/DAM,
// CeCILL-C).

//! The policies module: policy definitions (`define_policy` blocks),
//! with their actions, status managers, sort attributes and scopes
//! (stage 2a.3); fileclasses, their action parameters, and each policy's
//! rules, ignore conditions and ignored fileclasses (stage 2a.4).

use std::collections::BTreeMap;

use crate::access::{self, Config, Kind};
use crate::attrs::{self, AttrMask, ATTR_INDEX_FULLPATH, ATTR_INDEX_NAME, ATTR_INDEX_PARENT_ID, ATTR_INDEX_STRIPE_INFO};
use crate::boolexpr::{self, Ctx, Node, LRU_ATTR_INVAL};
use crate::cat;
use crate::cvt::eq_nocase;
use crate::helpers::{self as h, CfgError, EEXIST, ENOENT};
use crate::logs::{self, LogState, LVL_CRIT, LVL_MAJOR};
use crate::smi::Registry;
use crate::tree::Item;

const POLICY_DECLARATION: &[u8] = b"define_policy";
const POLICY_NAME_LEN: usize = 128;
const LOADER_TAG: &str = "PolicyLoader";

/// sort_order_t
pub const SORT_ASC: i32 = 1;
pub const SORT_DESC: i32 = 2;

/// policy_action_t
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Unset,
    None,
    Function(Vec<u8>),
    Command(Vec<Vec<u8>>),
}

impl Action {
    fn type_value(&self) -> i32 {
        match self {
            Action::Unset => 0,
            Action::None => 1,
            Action::Function(_) => 2,
            Action::Command(_) => 3,
        }
    }
}

/// policy_descr_t, as far as the definitions fill it.
#[derive(Clone, Debug)]
pub struct PolicyDescr {
    pub name: Vec<u8>,
    pub scope: Node,
    pub scope_mask: AttrMask,
    pub implements: Option<Vec<u8>>,
    pub status_current: Option<&'static str>,
    pub status_mgr: Option<u32>,
    pub default_action: Action,
    pub default_lru_sort_attr: u32,
    pub default_lru_sort_order: i32,
    /// rules.run_attr_mask
    pub run_attr_mask: AttrMask,
    pub manage_deleted: bool,
    /// rules.whitelist_rules: `ignore { ... }` conditions
    pub whitelist: Vec<Whitelist>,
    /// rules.ignore_list: `ignore_fileclass`, as fileclass indexes
    pub ignore_list: Vec<usize>,
    pub rules: Vec<Rule>,
}

/// action_params_t: key/value pairs (case-sensitive keys)
pub type Params = BTreeMap<Vec<u8>, Vec<u8>>;

/// whitelist_item_t
#[derive(Clone, Debug)]
pub struct Whitelist {
    pub expr: Node,
    pub mask: AttrMask,
}

/// rule_item_t
#[derive(Clone, Debug)]
pub struct Rule {
    pub id: Vec<u8>,
    /// target fileclasses, as indexes
    pub targets: Vec<usize>,
    pub condition: Node,
    pub action: Action,
    pub params: Params,
    pub attr_mask: AttrMask,
}

/// fileset_item_t
#[derive(Clone, Debug)]
pub struct Fileset {
    pub id: Vec<u8>,
    pub definition: Node,
    pub attr_mask: AttrMask,
    /// `report = yes|no`
    pub matchable: bool,
    pub used_in_policy: bool,
    /// <policy>_action_params, by lower-case policy name
    pub params: BTreeMap<Vec<u8>, Params>,
}

/// policies_t
#[derive(Clone, Debug, Default)]
pub struct Policies {
    pub policy_list: Vec<PolicyDescr>,
    pub manage_deleted: bool,
    pub filesets: Vec<Fileset>,
    pub global_fileset_mask: AttrMask,
}

// --- cmd() actions ---------------------------------------------------------------

/// The helpers Robinhood shipped under other names (C's renamed_cmds[] in
/// policy_loader.c; kept in sync with RENAMED_CMDS in
/// scripts/lamplighter-config).
const RENAMED_CMDS: &[(&str, &str)] = &[
    ("robinhood", "lamplighter"),
    ("rbh-report", "lamplighter-report"),
    ("rbh-find", "lux-find"),
    ("rbh-du", "lux-du"),
    ("rbh-diff", "lamplighter-diff"),
    ("rbh-undelete", "lamplighter-undelete"),
    ("rbh-rebind", "lamplighter-rebind"),
    ("rbh-config", "lamplighter-config"),
    ("rbh_cksum.sh", "lamplighter-cksum.sh"),
    ("rbhext_tool", "lamplighter-ext-tool"),
    ("rbhext_tool_svr", "lamplighter-ext-tool-svr"),
    ("rbhext_tool_clnt", "lamplighter-ext-tool-clnt"),
];

fn executable(path: &[u8]) -> bool {
    let Ok(p) = std::ffi::CString::new(path) else { return false };
    // SAFETY: a valid C string.
    unsafe { libc::access(p.as_ptr(), libc::X_OK) == 0 }
}

/// cmd_installed: a path is checked as is, a name in $PATH.
fn cmd_installed(prog: &[u8]) -> bool {
    use std::os::unix::ffi::OsStrExt;
    if prog.contains(&b'/') {
        return executable(prog);
    }
    let Some(path) = std::env::var_os("PATH") else { return false };
    path.as_bytes().split(|&c| c == b':').filter(|d| !d.is_empty()).any(|d| {
        executable(&crate::lexer::strncpy(&cat!(d, b"/", prog), 4096))
    })
}

/// translate_renamed_cmd
fn translate_renamed_cmd(log: &LogState, argv: &mut [Vec<u8>], param: &[u8], cmd: &[u8]) {
    let Some(arg0) = argv.first() else { return };
    let start = arg0.iter().rposition(|&c| c == b'/').map_or(0, |i| i + 1);
    let base = &arg0[start..];
    let Some((_, new_name)) = RENAMED_CMDS.iter().find(|(old, _)| old.as_bytes() == base) else { return };
    if cmd_installed(arg0) {
        logs::display(log, LVL_MAJOR, LOADER_TAG, &cat!(b"WARNING: ", param, b" = cmd(\"", cmd, b"\"): '", base,
            b"' is Robinhood's name for Lamplighter's '", new_name,
            b"'. It runs as written, because the old name is installed (lamplighter-compat). Please update the configuration: see 'lamplighter-config check'."));
        return;
    }
    let new_prog = cat!(&arg0[..start], new_name);
    logs::display(log, LVL_MAJOR, LOADER_TAG, &cat!(b"WARNING: ", param, b" = cmd(\"", cmd, b"\"): '", arg0,
        b"' is Robinhood's name for Lamplighter's '", new_name, b"' and is not installed, so '", new_prog,
        b"' runs instead. Please update the configuration: see 'lamplighter-config check'."));
    argv[0] = new_prog;
}

/// g_shell_parse_argv, from GLib itself (as the C code calls it)
pub mod glib {
    use std::os::raw::{c_char, c_int};

    #[repr(C)]
    struct GError {
        domain: u32,
        code: c_int,
        message: *mut c_char,
    }

    #[link(name = "glib-2.0")]
    extern "C" {
        fn g_shell_parse_argv(cmd: *const c_char, argcp: *mut c_int, argvp: *mut *mut *mut c_char,
                              error: *mut *mut GError) -> c_int;
        fn g_strfreev(v: *mut *mut c_char);
        fn g_error_free(e: *mut GError);
    }

    /// The words, or GLib's error message.
    pub fn shell_parse_argv(cmd: &[u8]) -> Result<Vec<Vec<u8>>, Vec<u8>> {
        let c = std::ffi::CString::new(crate::lexer::cstr(cmd)).expect("no NUL");
        let mut argv: *mut *mut c_char = std::ptr::null_mut();
        let mut err: *mut GError = std::ptr::null_mut();
        // SAFETY: GLib's documented contract: on success argv is a
        // NULL-terminated vector we free, on failure err is set.
        unsafe {
            if g_shell_parse_argv(c.as_ptr(), std::ptr::null_mut(), &mut argv, &mut err) == 0 {
                let msg = std::ffi::CStr::from_ptr((*err).message).to_bytes().to_vec();
                g_error_free(err);
                return Err(msg);
            }
            let mut out = Vec::new();
            let mut p = argv;
            while !(*p).is_null() {
                out.push(std::ffi::CStr::from_ptr(*p).to_bytes().to_vec());
                p = p.add(1);
            }
            g_strfreev(argv);
            Ok(out)
        }
    }
}

/// match_varname
fn match_varname(s: &[u8]) -> bool {
    if s.is_empty() {
        return true;
    }
    if !s[0].is_ascii_alphabetic() {
        return false;
    }
    s[1..].iter().all(|&c| c.is_ascii_alphanumeric() || c == b'_' || c == b'.')
}

/// params_mask: the attributes the {placeholders} of a string need, or
/// None after logging an error (an empty placeholder).
fn params_mask(log: &LogState, s: &[u8], descr: &[u8]) -> Option<AttrMask> {
    let mut mask = AttrMask::NULL;
    let mut pass = 0;
    loop {
        let Some(begin) = s[pass..].iter().position(|&c| c == b'{').map(|i| i + pass) else { break };
        let Some(end) = s[begin..].iter().position(|&c| c == b'}').map(|i| i + begin) else { break };
        if end == begin + 1 {
            logs::display(log, LVL_CRIT, "params", &cat!(b"ERROR: empty var name in ", descr));
            return None;
        }
        let name = &s[begin + 1..end];
        if !match_varname(name) {
            pass = begin + 1;
            continue;
        }
        let index = [("name", Some(ATTR_INDEX_NAME)), ("path", Some(ATTR_INDEX_FULLPATH)),
                     ("fullpath", Some(ATTR_INDEX_FULLPATH)), ("fid", None), ("parent_fid", Some(ATTR_INDEX_PARENT_ID)),
                     ("ost_pool", Some(ATTR_INDEX_STRIPE_INFO)), ("fsname", None), ("fsroot", None), ("fspath", None),
                     ("cfg", None)]
            .iter().find(|(n, _)| eq_nocase(n.as_bytes(), name)).and_then(|(_, i)| *i);
        if let Some(i) = index {
            mask.set_index(i);
        }
        pass = end + 1;
    }
    Some(mask)
}

/// parse_policy_action
pub fn parse_policy_action(reg: &mut Registry, log: &LogState, name: &[u8], value: &[u8], extra: &[Vec<u8>],
                           mask: &mut AttrMask) -> Result<Action, CfgError> {
    if eq_nocase(value, b"none") {
        if !extra.is_empty() {
            return Err(CfgError::inval(cat!(b"No extra argument is expected for '", name, b" = ", value, b"'")));
        }
        return Ok(Action::None);
    }
    if eq_nocase(value, b"cmd") {
        if extra.len() != 1 {
            return Err(CfgError::inval(cat!(b"A single argument is expected for cmd. E.g.: ", name,
                b" = cmd(\"myscript.sh\");")));
        }
        let mut argv = glib::shell_parse_argv(&extra[0]).map_err(|m| {
            CfgError::inval(cat!(b"Could not parse command ", crate::lexer::cstr(&extra[0]), b": ", m, b"\n"))
        })?;
        translate_renamed_cmd(log, &mut argv, name, crate::lexer::cstr(&extra[0]));
        for arg in &argv {
            let Some(m) = params_mask(log, arg, name) else {
                return Err(CfgError::inval(cat!(b"Unexpected parameters in ", name, b" cmd")));
            };
            *mask = mask.or(&m);
        }
        return Ok(Action::Command(argv));
    }
    if !extra.is_empty() {
        return Err(CfgError::inval(cat!(b"No extra argument is expected for '", name, b" = ", value, b"'")));
    }
    if !reg.action_exists(log, value) {
        return Err(CfgError::inval(cat!(name, b": unknown function '", value, b"'")));
    }
    Ok(Action::Function(value.to_vec()))
}

fn lower(s: &[u8]) -> Vec<u8> {
    s.iter().map(|c| c.to_ascii_lowercase()).collect()
}

/// The context the policy definitions read in.
pub struct Env<'a> {
    pub log: &'a LogState,
    pub uid_gid_as_numbers: bool,
    /// read-only tools' lenient load (see boolexpr::Ctx::lenient)
    pub lenient: bool,
}

/// parse_policy_decl
fn parse_policy_decl(cfg: &Config, blk: &Item, block_name: &[u8], pols: &Policies, reg: &mut Registry, env: &Env)
    -> Result<PolicyDescr, CfgError> {
    let log = env.log;
    let name = crate::lexer::cstr(access::block_id(blk).unwrap_or(b""));
    if pols.policy_list.iter().any(|p| eq_nocase(&p.name, name)) {
        return Err(CfgError::inval(cat!(b"Duplicate definition of policy '", name, b"'.")));
    }
    if name.len() > POLICY_NAME_LEN - 1 {
        return Err(CfgError::inval(format!("Policy name is too long (max: {}).", POLICY_NAME_LEN - 1).into_bytes()));
    }
    let mut p = PolicyDescr {
        name: name.to_vec(),
        scope: Node::Constant(false),
        scope_mask: AttrMask::NULL,
        implements: None,
        status_current: None,
        status_mgr: None,
        default_action: Action::Unset,
        default_lru_sort_attr: 0,
        default_lru_sort_order: 0,
        run_attr_mask: AttrMask::NULL,
        manage_deleted: false,
        whitelist: Vec::new(),
        ignore_list: Vec::new(),
        rules: Vec::new(),
    };
    let blk_and_name = cat!(block_name, b" ", name);

    let a = h::get_string(cfg, blk, block_name, b"default_action", h::MANDATORY, 1024, true)?;
    p.default_action = parse_policy_action(reg, log, b"default_action", &a.value, &a.extra, &mut p.run_attr_mask)?;

    let sm = match h::get_string(cfg, blk, block_name, b"status_manager", h::MANDATORY | h::NO_WILDCARDS, 1024, true) {
        Ok(v) => v,
        Err(mut e) => {
            if e.rc == ENOENT {
                e.msg.extend_from_slice(b"\nIf you don't need a status manager, you should explicitely specify: status_manager=none");
            }
            return Err(e);
        }
    };
    if eq_nocase(&sm.value, b"none") {
        if let Some(x) = sm.extra.first() {
            return Err(CfgError::inval(cat!(b"No argument expected after 'status_manager = none': found '", x, b"'")));
        }
    } else {
        let Some(smi) = reg.create_instance(log, &p.name, &sm.value) else {
            return Err(CfgError::inval(cat!(b"Could not load status manager '", sm.value, b"'")));
        };
        p.status_mgr = Some(smi);
        let sm_def = reg.smi(smi).sm;
        match sm.extra.len() {
            0 => {
                if sm_def.flags & crate::smi::SM_MULTI_ACTION != 0 {
                    return Err(CfgError::new(ENOENT, cat!(b"Missing mandatory argument for status_manager '", sm.value,
                        b"' in block '", blk_and_name, b"': implemented action.")));
                }
            }
            1 => {
                let x = &sm.extra[0];
                if eq_nocase(x, b"removed") || eq_nocase(x, b"deleted") {
                    if sm_def.flags & crate::smi::SM_DELETED == 0 {
                        return Err(CfgError::inval(cat!(b"'", x, b"' is specified for status manager '", sm.value,
                            b"' whereas it cannot handle deleted entries.")));
                    }
                    p.manage_deleted = true;
                    p.implements = Some(lower(x));
                } else if sm_def.supports_action(x) {
                    p.implements = Some(lower(x));
                } else {
                    return Err(CfgError::inval(cat!(b"status manager '", sm.value, b"' does not support action '", x,
                        b"' in block '", blk_and_name, b"'.")));
                }
            }
            n => {
                return Err(CfgError::inval(cat!(format!("Too many arguments ({n}) found for status_manager parameter '"),
                    sm.value, b"', in block '", blk_and_name, b"'.")));
            }
        }
    }

    let lru = h::get_string(cfg, blk, block_name, b"default_lru_sort_attr", h::NO_WILDCARDS | h::MANDATORY, 1024, true)?;
    match lru.extra.len() {
        0 => p.default_lru_sort_order = SORT_ASC,
        1 => {
            let x = &lru.extra[0];
            p.default_lru_sort_order = if eq_nocase(x, b"ASC") {
                SORT_ASC
            } else if eq_nocase(x, b"DESC") {
                SORT_DESC
            } else {
                return Err(CfgError::inval(cat!(b"Invalid sort order '", x, b"' in block '", block_name,
                    b"': 'asc' or 'desc' expected")));
            };
        }
        _ => {
            return Err(CfgError::inval(cat!(b"Too many parameters found for default_lru_sort_attr =  '", lru.value,
                b"' in block '", block_name, b"': '(asc)' or '(desc)' expected")));
        }
    }
    let attr = boolexpr::str2lru_attr(reg, log, p.status_mgr, &lru.value);
    if attr == LRU_ATTR_INVAL {
        return Err(CfgError::inval(cat!(b"Attribute not supported for 'default_lru_sort_attr': Expected: ",
            boolexpr::ALLOWED_LRU_ATTRS_STR, b"...")));
    }
    p.default_lru_sort_attr = attr;

    let mut unique = true;
    let Some(scope) = cfg.get_item_by_name(blk, b"scope", &mut unique) else {
        return Err(CfgError::new(ENOENT, cat!(b"Missing mandatory parameter 'scope' in block '", blk_and_name, b"'")));
    };
    let scope_line = access::line(scope).to_string();
    if !unique {
        return Err(CfgError::new(EEXIST, cat!(b"Duplicate scope declaration in block '", blk_and_name, b"', line ",
            scope_line, b".")));
    }
    let not_scope = || CfgError::inval(cat!(b"Sub-block (or 'scope = all') is expected for 'scope' item in block '",
        blk_and_name, b"', line ", scope_line));
    match access::kind(scope) {
        Kind::Var => {
            let (_, value, extra) = access::key_value(scope).expect("a variable");
            if !eq_nocase(value, b"all") {
                return Err(not_scope());
            }
            if extra {
                return Err(CfgError::inval(cat!(b"Unexpected argument after 'scope = all' in block '", blk_and_name,
                    b"', line ", scope_line)));
            }
            p.scope = Node::Constant(true);
            p.scope_mask = AttrMask::NULL;
        }
        Kind::Block => {
            let ctx = Ctx { reg, log, uid_gid_as_numbers: env.uid_gid_as_numbers, smi: p.status_mgr, lenient: env.lenient };
            let (n, m) = boolexpr::get_bool_expr(&ctx, scope, b"scope")?;
            p.scope = n;
            p.scope_mask = m;
        }
        _ => return Err(not_scope()),
    }

    match h::get_string(cfg, blk, block_name, b"status_current", h::NO_WILDCARDS, 1024, true) {
        Ok(v) => {
            let Some(smi) = p.status_mgr else {
                return Err(CfgError::inval(cat!(b"Can't specify a 'status_current' parameter without a status manager, in block '",
                    blk_and_name, b"', line ", scope_line)));
            };
            p.status_current = reg.smi(smi).sm.status(&v.value);
            if p.status_current.is_none() {
                return Err(CfgError::inval(cat!(b"Invalid value for 'status_current' parameter in block '", blk_and_name,
                    b"', line ", scope_line, b": '", v.value, b"' (valid status expected)")));
            }
        }
        Err(e) if e.rc == ENOENT => {}
        Err(e) => return Err(e),
    }

    let expect = ["status_manager", "scope", "default_action", "default_lru_sort_attr", "status_current"];
    for w in h::unknown_parameters(cfg, blk, block_name, &expect) {
        logs::display(log, LVL_CRIT, "Config Check", &w);
    }
    Ok(p)
}

/// read_policy_definitions
pub fn read_definitions(cfg: &Config, reg: &mut Registry, env: &Env) -> Result<Policies, CfgError> {
    let mut pols = Policies::default();
    for item in &cfg.items {
        if access::kind(item) != Kind::Block {
            continue;
        }
        let block_name = access::name(item).expect("a block");
        if !eq_nocase(block_name, POLICY_DECLARATION) {
            continue;
        }
        let p = parse_policy_decl(cfg, item, block_name, &pols, reg, env)?;
        if p.manage_deleted {
            pols.manage_deleted = true;
        }
        pols.policy_list.push(p);
    }
    Ok(pols)
}

// --- action parameters --------------------------------------------------------

const ACT_PARAMS: &[u8] = b"action_params";
const ACT_PARAMS_SFX: &[u8] = b"_action_params";
const FILESET_BLOCK: &[u8] = b"FileClass";
const FILESETS_SECTION: &[u8] = b"Filesets";
const FILESET_ID_LEN: usize = 128;
const RULE_ID_LEN: usize = 128;

/// A stored fileclass or rule name (cut to 127 bytes, as C stores it) and
/// a name from the configuration: the same if equal once cut, ignoring
/// case. (C compared the stored name with the whole one: two names longer
/// than 127 bytes that differ only after that were not seen as
/// duplicates, and such a fileclass could not be referred to by its
/// name. Fixed.)
fn same_name(stored: &[u8], name: &[u8]) -> bool {
    eq_nocase(stored, &crate::lexer::strncpy(name, FILESET_ID_LEN))
}
const CHK_TAG: &str = "PolicyCheck";

fn ends_nocase(s: &[u8], suffix: &[u8]) -> bool {
    s.len() >= suffix.len() && eq_nocase(&s[s.len() - suffix.len()..], suffix)
}

/// match_policy_action_params: "*_action_params" or "action_params"
fn is_action_params(s: &[u8]) -> bool {
    ends_nocase(s, ACT_PARAMS_SFX) || eq_nocase(s, ACT_PARAMS)
}

/// match_policy_action_hints: "*_hints" or "hints" (no longer supported)
fn is_action_hints(s: &[u8]) -> bool {
    ends_nocase(s, b"_hints") || eq_nocase(s, b"hints")
}

pub(crate) fn line_of(item: &Item) -> String {
    access::line(item).to_string()
}

/// The error C returns when an item is not `key = value`: -1, and the
/// message buffer as it was (empty at these points).
fn not_a_var() -> CfgError {
    CfgError::new(-1, Vec::new())
}

/// read_action_params
pub(crate) fn read_action_params(log: &LogState, block: &Item, params: &mut Params, mask: &mut AttrMask) -> Result<(), CfgError> {
    let bname = access::name(block).unwrap_or(b"");
    for item in access::content(block) {
        let Some((name, value, extra)) = access::key_value(item) else { return Err(not_a_var()) };
        if extra {
            return Err(CfgError::inval(cat!(b"Unexpected extra argument for parameter '", name, b"' in ", bname,
                b", line ", line_of(item), b".")));
        }
        if params.contains_key(name) {
            return Err(CfgError::new(EEXIST, cat!(b"Duplicate key '", name, b"' in block ", bname, b", line ",
                line_of(item), b".")));
        }
        params.insert(name.to_vec(), value.to_vec());
        let descr = cat!(bname, b"::", name, b" parameter, line ", line_of(item));
        let Some(m) = params_mask(log, value, &descr) else {
            return Err(CfgError::inval(cat!(b"Unexpected parameters in ", bname, b", line ", line_of(item), b".")));
        };
        *mask = mask.or(&m);
    }
    Ok(())
}

// --- fileclasses ------------------------------------------------------------------

/// read_fileclass_block: the fileclass, or the error. `pols` holds the
/// fileclasses read so far (and the policies, for action parameters).
fn read_fileclass_block(blk: &Item, pols: &mut Policies, reg: &Registry, env: &Env) -> Result<Fileset, CfgError> {
    let log = env.log;
    let name = crate::lexer::cstr(access::block_id(blk).unwrap_or(b""));
    if name.is_empty() {
        return Err(CfgError::inval(cat!(b"Fileclass name expected for block FileClass, line ", line_of(blk),
            b". e.g. FileClass myclass { ...")));
    }
    if pols.filesets.iter().any(|f| same_name(&f.id, name)) {
        return Err(CfgError::inval(cat!(b"Duplicate fileclass declaration: '", name, b"', line ", line_of(blk), b".")));
    }
    let mut cur = Fileset {
        id: crate::lexer::strncpy(name, FILESET_ID_LEN),
        definition: Node::Constant(false),
        attr_mask: AttrMask::NULL,
        matchable: true,
        used_in_policy: false,
        params: BTreeMap::new(),
    };
    let mut definition_done = false;
    for sub in access::content(blk) {
        match access::kind(sub) {
            Kind::Block => {
                let sub_name = access::name(sub).unwrap_or(b"");
                if eq_nocase(sub_name, b"definition") {
                    if definition_done {
                        return Err(CfgError::inval(cat!(b"Double fileclass definition in FileClass block, line ",
                            line_of(sub), b".")));
                    }
                    let (def, mask) = match access::content_kind(sub) {
                        Some(Kind::BoolExpr) => {
                            let ctx = Ctx { reg, log, uid_gid_as_numbers: env.uid_gid_as_numbers, smi: None, lenient: env.lenient };
                            boolexpr::get_bool_expr(&ctx, sub, b"definition")?
                        }
                        Some(Kind::Set) => {
                            // the fileclasses defined before this one. (C also
                            // found this one, still empty: a class naming
                            // itself was accepted and matched nothing. Fixed:
                            // an error.)
                            let (done, me) = (&pols.filesets, &cur);
                            let lookup = |n: &[u8]| -> Result<(Node, AttrMask), CfgError> {
                                if same_name(&me.id, n) {
                                    return Err(CfgError::inval(cat!(b"FileClass '", n, b"' refers to itself")));
                                }
                                done.iter().find(|f| same_name(&f.id, n))
                                    .map(|f| (f.definition.clone(), f.attr_mask))
                                    .ok_or_else(|| CfgError::new(ENOENT, cat!(b"FileClass '", n, b"' is undefined")))
                            };
                            boolexpr::get_set_expr(sub, b"definition", &lookup)?
                        }
                        _ => {
                            return Err(CfgError::inval(cat!(b"Boolean expression or set-based definition expected in block '",
                                sub_name, b"', line ", line_of(sub))));
                        }
                    };
                    cur.definition = def;
                    cur.attr_mask = mask;
                    pols.global_fileset_mask = pols.global_fileset_mask.or(&mask);
                    if mask.std & (attrs::mask(attrs::ATTR_INDEX_LAST_ACCESS) | attrs::mask(attrs::ATTR_INDEX_LAST_MOD)) != 0 {
                        logs::display(log, LVL_MAJOR, CHK_TAG, &cat!(b"WARNING: in FileClass '", cur.id, b"', line ",
                            line_of(sub), b": time-based conditions should be specified in policy condition instead of file class definition"));
                    }
                    definition_done = true;
                } else if is_action_params(sub_name) {
                    // read_fset_action_params
                    if sub_name.len() < ACT_PARAMS_SFX.len() {
                        return Err(CfgError::inval(cat!(b"unexpected block name '", sub_name, b"' in this context, line ",
                            line_of(sub), b": <policy_name>_action_params expected")));
                    }
                    let pol_name = &sub_name[..sub_name.len() - ACT_PARAMS_SFX.len()];
                    let Some(idx) = pols.policy_list.iter().position(|p| eq_nocase(&p.name, pol_name)) else {
                        return Err(CfgError::new(ENOENT, cat!(b"No declaration found for policy '", pol_name,
                            b"' while processing block '", sub_name, b"' line ", line_of(sub), b".")));
                    };
                    let params = cur.params.entry(lower(pol_name)).or_default();
                    read_action_params(log, sub, params, &mut pols.policy_list[idx].run_attr_mask)?;
                } else {
                    return Err(CfgError::inval(cat!(b"'", sub_name, b"' sub-block unexpected in FileClass block, line ",
                        line_of(sub), b".")));
                }
            }
            Kind::Var => {
                let (vname, value, extra) = access::key_value(sub).expect("a variable");
                if eq_nocase(vname, b"report") {
                    if extra {
                        return Err(CfgError::inval(cat!(b"Unexpected arguments for 'report' parameter, line ",
                            line_of(sub), b".")));
                    }
                    let b = crate::cvt::str2bool(value);
                    if b == -1 {
                        return Err(CfgError::inval(cat!(b"Boolean expected for 'report' parameter, line ",
                            line_of(sub), b".")));
                    }
                    cur.matchable = b != 0;
                } else if eq_nocase(vname, b"archive_id") || eq_nocase(vname, b"archive_num") {
                    return Err(CfgError::inval(cat!(b"archive_id parameter (line ", line_of(sub),
                        b") must be specified in a <policy>_action_params block.")));
                } else if is_action_hints(vname) {
                    return Err(CfgError::inval(cat!(b"line ", line_of(sub),
                        b": '<policy>_hints' parameters are no longer supported. Define a '<policy>_action_params' block instead.")));
                } else {
                    logs::display(log, LVL_CRIT, "Config Check", &cat!(b"WARNING: unknown parameter '", vname,
                        b"' in block '", FILESET_BLOCK, b"' line ", line_of(sub)));
                }
            }
            _ => {
                return Err(CfgError::inval(cat!(b"Unexpected item in FileClass block, line ", line_of(sub), b".")));
            }
        }
    }
    if !definition_done {
        return Err(CfgError::new(ENOENT, cat!(b"No definition in file class '", name, b"', line ", line_of(blk))));
    }
    Ok(cur)
}

/// read_filesets: FileClass blocks at the top level, and in Filesets
/// sections (the C code allocates a section's slots first; a fileclass
/// named before its definition is not found).
fn read_filesets(cfg: &Config, pols: &mut Policies, reg: &Registry, env: &Env) -> Result<(), CfgError> {
    pols.global_fileset_mask = AttrMask::NULL;
    pols.filesets.clear();
    for item in &cfg.items {
        if access::kind(item) != Kind::Block {
            continue;
        }
        let name = access::name(item).expect("a block");
        if eq_nocase(name, FILESET_BLOCK) {
            let f = read_fileclass_block(item, pols, reg, env)?;
            pols.filesets.push(f);
        } else if eq_nocase(name, FILESETS_SECTION) {
            for sub in access::content(item) {
                if access::kind(sub) != Kind::Block {
                    return Err(CfgError::inval(b"Only FileClass sub-blocks are expected in Filesets section".to_vec()));
                }
                let sub_name = access::name(sub).expect("a block");
                if !eq_nocase(sub_name, FILESET_BLOCK) {
                    return Err(CfgError::inval(cat!(b"'", sub_name, b"' sub-block unexpected in Filesets section, line ",
                        line_of(sub), b".")));
                }
                let f = read_fileclass_block(sub, pols, reg, env)?;
                pols.filesets.push(f);
            }
        }
    }
    Ok(())
}

// --- policy rules ----------------------------------------------------------------

/// parse_rule_block
fn parse_rule_block(item: &Item, block_name: &[u8], policy: &PolicyDescr, filesets: &mut [Fileset],
                    reg: &mut Registry, env: &Env) -> Result<Rule, CfgError> {
    let log = env.log;
    let rule_name = crate::lexer::cstr(access::block_id(item).unwrap_or(b""));
    if policy.rules.iter().any(|r| same_name(&r.id, rule_name)) {
        return Err(CfgError::inval(cat!(b"Rule name '", rule_name, b"' (line ", line_of(item),
            b") is already used by another rule in the policy.")));
    }
    let is_default = eq_nocase(rule_name, b"default");
    let mut rule = Rule {
        id: crate::lexer::strncpy(rule_name, RULE_ID_LEN),
        targets: Vec::new(),
        condition: Node::Constant(false),
        action: Action::Unset,
        params: Params::new(),
        attr_mask: AttrMask::NULL,
    };
    let mut has_target = false;
    let mut definition_done = false;
    let blk_and_rule = cat!(block_name, b" ", rule_name);
    for sub in access::content(item) {
        if access::kind(sub) == Kind::Block {
            let sub_name = access::name(sub).unwrap_or(b"");
            if is_action_params(sub_name) {
                // read_policy_action_params
                if !eq_nocase(sub_name, ACT_PARAMS) && !eq_nocase(sub_name, &cat!(policy.name, ACT_PARAMS_SFX)) {
                    return Err(CfgError::inval(cat!(b"Unexpected block name '", sub_name, b"' (line ", line_of(sub),
                        b"): action_params or ", policy.name, b"_action_params expected.")));
                }
                read_action_params(log, sub, &mut rule.params, &mut rule.attr_mask)?;
                continue;
            } else if !eq_nocase(sub_name, b"condition") {
                return Err(CfgError::inval(cat!(b"'", sub_name, b"' sub-block unexpected in ", block_name,
                    b" block, line ", line_of(sub), b".")));
            }
            if definition_done {
                return Err(CfgError::inval(cat!(b"Double condition in policy rule '", rule_name, b"', line ",
                    line_of(sub), b".")));
            }
            let ctx = Ctx { reg, log, uid_gid_as_numbers: env.uid_gid_as_numbers, smi: policy.status_mgr, lenient: env.lenient };
            let (cond, mask) = boolexpr::get_bool_expr(&ctx, sub, b"condition")?;
            rule.condition = cond;
            rule.attr_mask = rule.attr_mask.or(&mask);
            definition_done = true;
            continue;
        }
        let Some((vname, value, extra)) = access::key_value(sub) else {
            return Err(CfgError::new(-1, cat!(b"Failed to parse configuration item line ", line_of(sub),
                b" (block or key=value expected)")));
        };
        if eq_nocase(vname, b"target_fileclass") {
            if is_default {
                return Err(CfgError::inval(cat!(b"No target_fileclass expected for default policy, line ",
                    line_of(sub), b".")));
            }
            if extra {
                return Err(CfgError::inval(cat!(b"Unexpected arguments for ", vname, b" parameter, line ",
                    line_of(sub), b".")));
            }
            let Some(fs) = filesets.iter().position(|f| same_name(&f.id, value)) else {
                return Err(CfgError::inval(cat!(b"Policy rule references unknown fileclass '", value, b"', line ",
                    line_of(sub), b".")));
            };
            filesets[fs].used_in_policy = true;
            // a target of another rule, or of this one already (C checked
            // the other rules only: a class named twice in one rule was
            // accepted. Fixed.)
            let owner = policy.rules.iter().find(|r| r.targets.contains(&fs)).map(|r| &r.id)
                .or_else(|| rule.targets.contains(&fs).then_some(&rule.id));
            if let Some(id) = owner {
                return Err(CfgError::inval(cat!(b"Fileclass '", value, b"' is already a target of policy rule '",
                    id, b"'")));
            }
            if policy.ignore_list.contains(&fs) {
                return Err(CfgError::inval(cat!(b"Fileclass '", value,
                    b"' is simultaneously ignored and referenced as a target for policy '", rule_name, b"'")));
            }
            has_target = true;
            rule.targets.push(fs);
            rule.attr_mask = rule.attr_mask.or(&filesets[fs].attr_mask);
        } else if eq_nocase(vname, b"action") {
            let args = if extra { access::extra_args(sub) } else { Vec::new() };
            rule.action = parse_policy_action(reg, log, b"action", value, &args, &mut rule.attr_mask)?;
        } else if is_action_hints(vname) {
            return Err(CfgError::inval(cat!(b"line ", line_of(sub), b": '", vname,
                b"' parameters are no longer supported. Define an 'action_params' block instead.")));
        } else if eq_nocase(vname, b"archive_id") || eq_nocase(vname, b"archive_num") {
            return Err(CfgError::inval(cat!(b"archive_id parameter (line ", line_of(sub),
                b") must be specified in a <policy>_action_params block.")));
        } else if eq_nocase(vname, b"condition") {
            if !eq_nocase(value, b"true") {
                return Err(CfgError::inval(cat!(b"Sub-block (or 'condition = true') is expected for '", vname,
                    b"' item in block '", blk_and_rule, b"', line ", line_of(sub))));
            }
            if extra {
                return Err(CfgError::inval(cat!(b"Unexpected argument after 'condition = true' in block '",
                    blk_and_rule, b"', line ", line_of(sub))));
            }
            if definition_done {
                return Err(CfgError::inval(cat!(b"Double condition in policy rule '", rule_name, b"', line ",
                    line_of(sub), b".")));
            }
            rule.condition = Node::Constant(true);
            definition_done = true;
        } else {
            logs::display(log, LVL_CRIT, "Config Check", &cat!(b"WARNING: unknown parameter '", vname,
                b"' in block '", block_name, b"' line ", line_of(sub)));
        }
    }
    if !definition_done {
        return Err(CfgError::inval(cat!(b"No condition specified in policy rule '", rule_name, b"', line ",
            line_of(item))));
    }
    if !has_target && !is_default {
        return Err(CfgError::inval(cat!(b"No target fileclass specified in policy rule '", rule_name, b"', line ",
            line_of(item), b" (or define a 'default' rule to match all entries).")));
    }
    Ok(rule)
}

/// read_policy: the <policy>_rules block (or the deprecated
/// <policy>_policies), if any.
fn read_policy(cfg: &Config, pols: &mut Policies, index: usize, reg: &mut Registry, env: &Env) -> Result<(), CfgError> {
    let log = env.log;
    let pname = pols.policy_list[index].name.clone();
    let mut section_name = cat!(pname, b"_rules");
    let section = match h::get_block(cfg, &section_name) {
        Ok(s) => s,
        Err(e) if e.rc == ENOENT => {
            section_name = cat!(pname, b"_policies");
            match h::get_block(cfg, &section_name) {
                Ok(s) => {
                    logs::display(log, LVL_MAJOR, LOADER_TAG, &cat!(b"WARNING: '*_policies' block names are deprecated. Rename '",
                        section_name, b"' block to '", pname, b"_rules'."));
                    s
                }
                Err(e) if e.rc == ENOENT => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        Err(e) => return Err(e),
    };
    // rh_config_CountItemNames fails on any item that is neither a block
    // nor a variable, before anything is read
    if access::content(section).iter().any(|i| !matches!(access::kind(i), Kind::Block | Kind::Var)) {
        return Err(CfgError::new(-1, Vec::new()));
    }
    let Policies { policy_list, filesets, .. } = pols;
    for item in access::content(section) {
        let policy = &mut policy_list[index];
        if access::kind(item) == Kind::Block {
            let item_name = access::name(item).expect("a block");
            if eq_nocase(item_name, b"ignore") {
                let ctx = Ctx { reg, log, uid_gid_as_numbers: env.uid_gid_as_numbers, smi: policy.status_mgr, lenient: env.lenient };
                let (expr, mask) = boolexpr::get_bool_expr(&ctx, item, item_name)?;
                policy.run_attr_mask = policy.run_attr_mask.or(&mask);
                policy.whitelist.push(Whitelist { expr, mask });
            } else if eq_nocase(item_name, b"rule") || eq_nocase(item_name, b"policy") {
                let rule = parse_rule_block(item, item_name, policy, filesets, reg, env)?;
                policy.run_attr_mask = policy.run_attr_mask.or(&rule.attr_mask);
                policy.rules.push(rule);
            } else {
                return Err(CfgError::inval(cat!(b"'", item_name, b"' sub-block unexpected in ", section_name,
                    b" block, line ", line_of(item), b".")));
            }
        } else {
            let (vname, value, extra) = access::key_value(item).expect("a variable");
            if !eq_nocase(vname, b"ignore_fileclass") {
                return Err(CfgError::inval(cat!(b"'", vname, b"' parameter unexpected in ", section_name,
                    b" block, line ", line_of(item), b".")));
            }
            if extra {
                return Err(CfgError::inval(cat!(b"Unexpected arguments for ", vname, b" parameter, line ",
                    line_of(item), b".")));
            }
            let Some(fs) = filesets.iter().position(|f| same_name(&f.id, value)) else {
                return Err(CfgError::inval(cat!(b"Policy definition references unknown fileclass '", value, b"', line ",
                    line_of(item), b".")));
            };
            filesets[fs].used_in_policy = true;
            if let Some(r) = policy.rules.iter().find(|r| r.targets.contains(&fs)) {
                return Err(CfgError::inval(cat!(b"Fileclass '", value,
                    b"' is simultaneously ignored and referenced as a target for policy '", r.id, b"'")));
            }
            policy.run_attr_mask = policy.run_attr_mask.or(&filesets[fs].attr_mask);
            policy.ignore_list.push(fs);
        }
    }
    Ok(())
}

/// read_policies (all of the module) and set_policies (which translates
/// the status managers' masks once they all exist).
pub fn read_policies(cfg: &Config, reg: &mut Registry, env: &Env) -> Result<Policies, CfgError> {
    let mut pols = read_definitions(cfg, reg, env)?;
    read_filesets(cfg, &mut pols, reg, env)?;
    for i in 0..pols.policy_list.len() {
        read_policy(cfg, &mut pols, i, reg, env)?;
    }
    reg.update_masks();
    Ok(pols)
}

// --- the harness's dump (dump_defs in rust/difftest/c/cfgload.c) -------------------

pub(crate) fn dump_action(o: &mut Vec<u8>, a: &Action) {
    o.extend_from_slice(format!(" action={}", a.type_value()).as_bytes());
    match a {
        Action::Function(f) => {
            o.push(b':');
            boolexpr::esc(o, f);
        }
        Action::Command(argv) => {
            for (i, x) in argv.iter().enumerate() {
                o.push(if i == 0 { b':' } else { b',' });
                boolexpr::esc(o, x);
            }
        }
        _ => {}
    }
}

pub(crate) fn dump_params(o: &mut Vec<u8>, p: &Params) {
    o.push(b'{');
    for (i, (k, v)) in p.iter().enumerate() {
        if i > 0 {
            o.push(b',');
        }
        boolexpr::esc(o, k);
        o.push(b':');
        boolexpr::esc(o, v);
    }
    o.push(b'}');
}

fn dump_str(o: &mut Vec<u8>, n: &Node, numbers: bool) {
    match boolexpr::to_str(n, numbers) {
        Some(s) => boolexpr::esc(o, &s),
        None => boolexpr::esc(o, b"<error>"),
    }
}

/// The harness's "policies" dump: definitions, rules, fileclasses, and
/// the status managers' translated masks.
pub fn dump_full(pols: &Policies, reg: &Registry, numbers: bool) -> Vec<u8> {
    let mut o = b"policies\n".to_vec();
    o.extend_from_slice(&dump_with(pols, reg, numbers, true));
    o
}

pub fn dump(pols: &Policies, reg: &Registry, uid_gid_as_numbers: bool) -> Vec<u8> {
    dump_with(pols, reg, uid_gid_as_numbers, false)
}

fn dump_with(pols: &Policies, reg: &Registry, uid_gid_as_numbers: bool, full: bool) -> Vec<u8> {
    use boolexpr::esc;
    let numbers = uid_gid_as_numbers;
    let mut o = format!("defs count={} manage_deleted={}\n", pols.policy_list.len(), pols.manage_deleted as u32).into_bytes();
    for s in &reg.instances {
        o.extend_from_slice(format!("smi {} name=", s.smi_index).as_bytes());
        esc(&mut o, &s.instance_name);
        o.extend_from_slice(b" db_field=");
        esc(&mut o, &s.db_field);
        o.extend_from_slice(b" user_name=");
        esc(&mut o, &s.user_name);
        o.extend_from_slice(b" sm=");
        esc(&mut o, s.sm.name.as_bytes());
        o.extend_from_slice(format!(" info_offset={}", s.sm_info_offset).as_bytes());
        if full {
            o.extend_from_slice(format!(" fresh={} cached={} softrm_filter={} softrm_table={}", s.status_mask_fresh.dump(),
                s.status_mask_cached.dump(), s.softrm_filter_mask.dump(), s.softrm_table_mask.dump()).as_bytes());
        }
        o.push(b'\n');
    }
    for (i, a) in reg.attrs.iter().enumerate() {
        o.extend_from_slice(format!("sm_attr {i} db=").as_bytes());
        esc(&mut o, &a.db_attr_name);
        o.extend_from_slice(b" user=");
        esc(&mut o, &a.user_attr_name);
        o.extend_from_slice(format!(" smi={}\n", a.smi).as_bytes());
    }
    for p in &pols.policy_list {
        o.extend_from_slice(b"policy ");
        esc(&mut o, &p.name);
        dump_action(&mut o, &p.default_action);
        o.extend_from_slice(format!(" run_mask={}", p.run_attr_mask.dump()).as_bytes());
        match p.status_mgr {
            Some(s) => o.extend_from_slice(format!(" smi={s}").as_bytes()),
            None => o.extend_from_slice(b" smi=-"),
        }
        o.extend_from_slice(b" implements=");
        match &p.implements {
            Some(x) => esc(&mut o, x),
            None => o.push(b'-'),
        }
        o.extend_from_slice(format!(" manage_deleted={} lru_attr={:x} lru_order={} scope_mask={} status_current=",
            p.manage_deleted as i32, p.default_lru_sort_attr, p.default_lru_sort_order, p.scope_mask.dump()).as_bytes());
        match p.status_current {
            Some(x) => esc(&mut o, x.as_bytes()),
            None => o.push(b'-'),
        }
        o.extend_from_slice(b"\n  scope ");
        boolexpr::dump(&mut o, &p.scope);
        o.extend_from_slice(b"\n  scope_str ");
        dump_str(&mut o, &p.scope, numbers);
        o.push(b'\n');
        if !full {
            continue;
        }
        for (i, w) in p.whitelist.iter().enumerate() {
            o.extend_from_slice(format!("  ignore {i} mask={} ", w.mask.dump()).as_bytes());
            boolexpr::dump(&mut o, &w.expr);
            o.push(b' ');
            dump_str(&mut o, &w.expr, numbers);
            o.push(b'\n');
        }
        for f in &p.ignore_list {
            o.extend_from_slice(format!("  ignore_fileclass {f}\n").as_bytes());
        }
        for r in &p.rules {
            o.extend_from_slice(b"  rule ");
            esc(&mut o, &r.id);
            o.extend_from_slice(b" targets=");
            o.extend_from_slice(r.targets.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(",").as_bytes());
            dump_action(&mut o, &r.action);
            o.extend_from_slice(format!(" mask={} params=", r.attr_mask.dump()).as_bytes());
            dump_params(&mut o, &r.params);
            o.extend_from_slice(b"\n    condition ");
            boolexpr::dump(&mut o, &r.condition);
            o.extend_from_slice(b"\n    condition_str ");
            dump_str(&mut o, &r.condition, numbers);
            o.push(b'\n');
        }
    }
    if full {
        o.extend_from_slice(format!("filesets count={} mask={}\n", pols.filesets.len(), pols.global_fileset_mask.dump()).as_bytes());
        for (i, f) in pols.filesets.iter().enumerate() {
            o.extend_from_slice(format!("fileclass {i} ").as_bytes());
            esc(&mut o, &f.id);
            o.extend_from_slice(format!(" matchable={} used_in_policy={} mask={}\n  definition ", f.matchable as u32,
                f.used_in_policy as u32, f.attr_mask.dump()).as_bytes());
            boolexpr::dump(&mut o, &f.definition);
            o.extend_from_slice(b"\n  definition_str ");
            dump_str(&mut o, &f.definition, numbers);
            o.push(b'\n');
            for (pol, params) in &f.params {
                o.extend_from_slice(b"  params ");
                esc(&mut o, pol);
                o.push(b' ');
                dump_params(&mut o, params);
                o.push(b'\n');
            }
        }
    }
    o
}
