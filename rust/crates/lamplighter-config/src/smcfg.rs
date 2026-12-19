// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/policies/status_manager.c (smi_cfg_hdlr)
// and the configuration code of src/modules/modeguard.c, lhsm.c and
// backup.c (Copyright (C) CEA/DAM, CeCILL-C).

//! The status managers module: each status manager instance reads its
//! module's configuration block, in instance order (modeguard_config,
//! lhsm_config, backup_config or shook_config). Instances of one module
//! read the same block.
//!
//! The lhsm, backup and shook readers exist only in Lustre builds and are
//! tested only on POSIX builds until a Lustre system is available
//! (doc/RUST-PLAN.md).

use crate::access::Config;
use crate::cat;
use crate::helpers::{self as h, optional, CfgError, ENOENT};
use crate::logs::{self, LogState, LVL_CRIT, LVL_DEBUG, LVL_MAJOR};
use crate::smi::{Registry, SmConfigKind};

/// A status manager instance's configuration.
#[derive(Clone, Debug)]
pub enum SmConfig {
    None,
    Modeguard(ModeguardConfig),
    Lhsm { rebind_cmd: Option<Vec<Vec<u8>>>, uuid_xattr: Vec<u8>, strict_uuid: bool },
    Backup {
        root: Vec<u8>,
        mnt_type: Vec<u8>,
        check_mounted: bool,
        compress: bool,
        copy_timeout: i64,
        shook_cfg: Vec<u8>,
        recovery_action: crate::policies::Action,
    },
}

/// modeguard_config_t: the mode bits to set and to clear.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModeguardConfig {
    pub set_mask: u32,
    pub clear_mask: u32,
    /// The configuration gives `set_mask`. The default one (setgid) is for
    /// directories only: C applied it to every entry in the policy's scope,
    /// so a policy on files that only cleared bits made them setgid.
    pub set_given: bool,
}

impl Default for ModeguardConfig {
    /// modeguard_cfg_set_default: DEFAULT_SET_MASK, DEFAULT_CLEAR_MASK
    fn default() -> ModeguardConfig {
        ModeguardConfig { set_mask: 0o2000, clear_mask: 0, set_given: false }
    }
}

impl ModeguardConfig {
    /// The bits to set on an entry of this type
    fn set_for(&self, type_: Option<&[u8]>) -> u32 {
        if self.set_given || type_ == Some(b"dir") { self.set_mask } else { 0 }
    }

    /// The mode an entry must have: `mode` with the bits set and cleared.
    /// `type_`: the entry's, as the database names it ("dir", not the
    /// configuration's "directory"), or None when it is not known (then the
    /// default `set_mask` is not applied).
    pub fn fixed_mode(&self, type_: Option<&[u8]>, mode: u32) -> u32 {
        let set = self.set_for(type_);
        (mode | set) & !self.clear_mask
    }

    /// Whether an entry has the mode it must have (`fixed_mode`'s rule). A
    /// bit both set and cleared is never right, as in C.
    pub fn is_ok(&self, type_: Option<&[u8]>, mode: u32) -> bool {
        let set = self.set_for(type_);
        mode & set == set && mode & self.clear_mask == 0
    }
}

fn unknown(cfg: &Config, block: &crate::tree::Item, name: &[u8], allowed: &[&str], log: &LogState) {
    for w in h::unknown_parameters(cfg, block, name, allowed) {
        logs::display(log, LVL_CRIT, "Config Check", &w);
    }
}

/// get_cfg_block for an optional block: None when it is missing.
fn optional_block<'a>(cfg: &'a Config, name: &[u8]) -> Result<Option<&'a crate::tree::Item>, CfgError> {
    match h::get_block(cfg, name) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.rc == ENOENT => Ok(None),
        Err(e) => Err(e),
    }
}

const MODEGUARD_BLOCK: &[u8] = b"modeguard_config";

/// parse_param_octal: the value, stored only when it is valid; an invalid
/// one leaves the default, as the "not set" message says. (C stored the
/// digits read before the error: "77x" set the mask to 077. Fixed.)
fn parse_octal(log: &LogState, s: &[u8], name: &str, out: &mut u32) -> bool {
    let (v, errno, end) = crate::cvt::strtol(s, 8);
    if end == 0 || end != s.len() || errno == libc::ERANGE {
        logs::display(log, LVL_MAJOR, "modeguard_config", format!("Error: invalid value for '{name}'").as_bytes());
        return false;
    }
    *out = v as u32;
    true
}

/// modeguard_cfg_read
fn read_modeguard(cfg: &Config, log: &LogState) -> Result<SmConfig, CfgError> {
    let mut c = ModeguardConfig::default();
    let Some(b) = optional_block(cfg, MODEGUARD_BLOCK)? else {
        return Ok(SmConfig::Modeguard(c));
    };
    let set_str = optional(h::get_string(cfg, b, MODEGUARD_BLOCK, b"set_mask", 0, 8, false), 0)?.unwrap_or_default();
    let clear_str = optional(h::get_string(cfg, b, MODEGUARD_BLOCK, b"clear_mask", 0, 8, false), 0)?.unwrap_or_default();
    unknown(cfg, b, MODEGUARD_BLOCK, &["set_mask", "clear_mask"], log);
    for (name, s, field, given) in [("set_mask", &set_str, &mut c.set_mask, &mut c.set_given),
                                    ("clear_mask", &clear_str, &mut c.clear_mask, &mut false)] {
        if !s.is_empty() && parse_octal(log, s, name, field) {
            *given = true;
            logs::display(log, LVL_DEBUG, "modeguard_config", format!("{name} set to {:04o}", *field).as_bytes());
        } else {
            logs::display(log, LVL_DEBUG, "modeguard_config", format!("{name} not set").as_bytes());
        }
    }
    Ok(SmConfig::Modeguard(c))
}

const DEFAULT_REBIND_CMD: &[u8] = b"lhsmtool_posix --archive={archive_id} --rebind {oldfid} {newfid} {fsroot}";

/// lhsm_cfg_read
fn read_lhsm(cfg: &Config, log: &LogState) -> Result<SmConfig, CfgError> {
    const BLOCK: &[u8] = b"lhsm_config";
    let mut rebind_cmd = crate::policies::glib::shell_parse_argv(DEFAULT_REBIND_CMD).ok();
    let mut uuid_xattr = Vec::new();
    let mut strict_uuid = true;
    if let Some(b) = optional_block(cfg, BLOCK)? {
        if let Some(c) = optional(h::get_command(cfg, b, BLOCK, b"rebind_cmd", 0), 0)? {
            rebind_cmd = c;
        }
        unknown(cfg, b, BLOCK, &["rebind_cmd", "uuid"], log);
        let mut unique = true;
        if cfg.find_item_by_name(b"lhsm_config::uuid", &mut unique).is_some() {
            let u = h::get_block(cfg, b"lhsm_config::uuid")?;
            if let Some(x) = optional(h::get_string(cfg, u, b"uuid", b"xattr", 0, 256, false), 0)? {
                uuid_xattr = x;
            }
            if let Some(x) = optional(h::get_bool(cfg, u, b"uuid", b"strict_uuid", 0, false), 0)? {
                strict_uuid = x;
            }
            unknown(cfg, u, b"uuid", &["xattr", "strict_uuid"], log);
        }
    }
    Ok(SmConfig::Lhsm { rebind_cmd, uuid_xattr, strict_uuid })
}

/// backup_cfg_read (librbh_mod_backup, or librbh_mod_shook with shook_cfg)
fn read_backup(cfg: &Config, reg: &mut Registry, log: &LogState, shook: bool) -> Result<SmConfig, CfgError> {
    let block: &[u8] = if shook { b"shook_config" } else { b"backup_config" };
    let mut root = b"/backend".to_vec();
    let mut mnt_type = b"nfs".to_vec();
    let (mut check_mounted, mut compress, mut copy_timeout) = (true, false, 6 * 3600i64);
    let mut shook_cfg = b"/etc/shook.cfg".to_vec();
    let mut recovery_action = crate::policies::Action::Unset;
    if let Some(b) = optional_block(cfg, block)? {
        let f = h::ABSOLUTE_PATH | h::REMOVE_FINAL_SLASH | h::NO_WILDCARDS | h::NOT_EMPTY;
        if let Some(x) = optional(h::get_string(cfg, b, block, b"root", f, 4096, false), f)? {
            root = x;
        }
        if let Some(x) = optional(h::get_string(cfg, b, block, b"mnt_type", 0, 256, false), 0)? {
            mnt_type = x;
        }
        if let Some(x) = optional(h::get_bool(cfg, b, block, b"check_mounted", 0, false), 0)? {
            check_mounted = x;
        }
        if let Some(x) = optional(h::get_bool(cfg, b, block, b"compress", 0, false), 0)? {
            compress = x;
        }
        if let Some(x) = optional(h::get_duration(cfg, b, block, b"copy_timeout", 0, false), 0)? {
            copy_timeout = x;
        }
        if shook {
            let f = h::ABSOLUTE_PATH | h::NO_WILDCARDS;
            if let Some(x) = optional(h::get_string(cfg, b, block, b"shook_cfg", f, 4096, false), f)? {
                shook_cfg = x;
            }
        }
        let a = h::get_string(cfg, b, block, b"recovery_action", h::MANDATORY, 4096, true)?;
        let mut mask = crate::attrs::AttrMask::NULL;
        recovery_action = crate::policies::parse_policy_action(reg, log, b"recovery_action", &a.value, &a.extra,
                                                               &mut mask)?;
        let mut allowed = vec!["root", "mnt_type", "check_mounted", "copy_timeout", "compress", "recovery_action"];
        if shook {
            allowed.push("shook_cfg");
        }
        unknown(cfg, b, block, &allowed, log);
    }
    Ok(SmConfig::Backup { root, mnt_type, check_mounted, compress, copy_timeout, shook_cfg, recovery_action })
}

/// smi_cfg_read: every instance's configuration, in instance order.
pub fn read_all(cfg: &Config, reg: &mut Registry, log: &LogState) -> Result<Vec<SmConfig>, CfgError> {
    let mut out = Vec::new();
    for i in 0..reg.instances.len() {
        let smi = &reg.instances[i];
        let (kind, sm_name) = (smi.sm.config, smi.sm.name);
        if kind != SmConfigKind::None {
            logs::display(log, LVL_DEBUG, "smi_cfg", &cat!(b"Loading status manager '", smi.instance_name, b"' config"));
        }
        out.push(match kind {
            SmConfigKind::None => SmConfig::None,
            SmConfigKind::Modeguard => read_modeguard(cfg, log)?,
            SmConfigKind::Lhsm => read_lhsm(cfg, log)?,
            SmConfigKind::Backup => read_backup(cfg, reg, log, sm_name == "shook")?,
        });
    }
    Ok(out)
}

/// The harness's "smi" dump (dump_smi in rust/difftest/c/cfgload.c).
pub fn dump(cfgs: &[SmConfig], reg: &Registry) -> Vec<u8> {
    let mut o = format!("smi count={}\n", reg.instances.len()).into_bytes();
    for (i, smi) in reg.instances.iter().enumerate() {
        o.extend_from_slice(format!("smicfg {i} ").as_bytes());
        crate::boolexpr::esc(&mut o, smi.sm.name.as_bytes());
        if let Some(SmConfig::Modeguard(ModeguardConfig { set_mask, clear_mask, .. })) = cfgs.get(i) {
            o.extend_from_slice(format!(" set_mask={set_mask:o} clear_mask={clear_mask:o}").as_bytes());
        }
        o.push(b'\n');
    }
    o
}

#[cfg(test)]
mod tests {
    use super::ModeguardConfig;

    const FILE: Option<&[u8]> = Some(b"file");
    const DIR: Option<&[u8]> = Some(b"dir");

    /// The default set_mask (setgid) is for directories only.
    #[test]
    fn default_setgid_on_directories_only() {
        let c = ModeguardConfig { clear_mask: 0o002, ..Default::default() };
        assert_eq!(c.fixed_mode(DIR, 0o777), 0o2775);
        for t in [FILE, Some(b"symlink"), Some(b"fifo"), None] {
            assert_eq!(c.fixed_mode(t, 0o666), 0o664);
            assert_eq!(c.fixed_mode(t, 0o777), 0o775);
            assert!(c.is_ok(t, 0o644));
            assert!(!c.is_ok(t, 0o666));
        }
        assert!(!c.is_ok(DIR, 0o755));
        assert!(c.is_ok(DIR, 0o2755));
        // a setgid bit a file has is left alone
        assert_eq!(c.fixed_mode(FILE, 0o2757), 0o2755);
    }

    /// A set_mask in the configuration applies to every type, as in C.
    #[test]
    fn explicit_masks_on_every_type() {
        let c = ModeguardConfig { set_mask: 0o2000, clear_mask: 0o002, set_given: true };
        assert_eq!(c.fixed_mode(FILE, 0o666), 0o2664);
        assert_eq!(c.fixed_mode(DIR, 0o777), 0o2775);
        assert!(!c.is_ok(FILE, 0o644));
        let c = ModeguardConfig { set_mask: 0, clear_mask: 0o002, set_given: true };
        assert_eq!(c.fixed_mode(DIR, 0o777), 0o775);
        assert!(c.is_ok(DIR, 0o755));
    }
}
