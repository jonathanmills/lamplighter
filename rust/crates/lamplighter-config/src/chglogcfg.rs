// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/chglog_reader/chglog_reader_config.c
// (Copyright (C) CEA/DAM, CeCILL-C).

//! The configuration of the changelog reader (the ChangeLog block, stage
//! 5c): the MDTs to read and the reader's batching parameters. Only the
//! daemon of a build with changelogs loads it.

use crate::access::{self, Config, Kind};
use crate::cat;
use crate::helpers::{self as h, optional, CfgError, EEXIST, ENOENT};
use crate::logs::{self, LogState, LVL_CRIT, LVL_EVENT, LVL_MAJOR};
use crate::tree::Item;

const CHGLOG: &[u8] = b"ChangeLog";
const MDT_BLOCK: &[u8] = b"MDT";
/// MDT_NAME_MAX, READER_ID_MAX: the C buffers (with their final NUL)
pub const MDT_NAME_MAX: usize = 32;
pub const READER_ID_MAX: usize = 16;
const DEFAULT_MDT: &[u8] = b"MDT0000";
const DEFAULT_READER: &[u8] = b"cl1";

/// mdt_def_t
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MdtDef {
    pub mdt_name: Vec<u8>,
    pub reader_id: Vec<u8>,
}

/// chglog_reader_config_t
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChglogConfig {
    pub mdt_def: Vec<MdtDef>,
    pub batch_ack_count: i32,
    pub force_polling: bool,
    pub polling_interval: i64,
    pub queue_max_size: i32,
    pub queue_max_age: i64,
    pub queue_check_interval: i64,
    pub commit_update_max_delay: i64,
    pub commit_update_max_delta: i64,
    pub mds_has_lu543: bool,
    pub mds_has_lu1331: bool,
}

impl Default for ChglogConfig {
    /// cl_reader_set_default_cfg
    fn default() -> ChglogConfig {
        ChglogConfig {
            mdt_def: vec![MdtDef { mdt_name: DEFAULT_MDT.to_vec(), reader_id: DEFAULT_READER.to_vec() }],
            // poll until changelog's follow flag is implemented in llapi
            force_polling: true,
            polling_interval: 1,
            queue_max_size: 1000,
            queue_max_age: 5,
            queue_check_interval: 1,
            commit_update_max_delay: 5,
            commit_update_max_delta: 10000,
            mds_has_lu543: false,
            mds_has_lu1331: false,
            // acknowledge 1024 records at once
            batch_ack_count: 1024,
        }
    }
}

/// rh_config_GetKeyValueByName: a parameter's value (None when missing or
/// not a parameter), and whether it is unique
fn key_value<'a>(cfg: &Config, block: &'a Item, key: &[u8]) -> (Option<&'a [u8]>, bool) {
    let mut unique = true;
    match cfg.get_item_by_name(block, key, &mut unique) {
        Some(item) if access::kind(item) == Kind::Var => (access::key_value(item).map(|(_, v, _)| v), unique),
        _ => (None, unique),
    }
}

/// parse_mdt_block
fn parse_mdt_block(cfg: &Config, blk: &Item, log: &LogState) -> Result<MdtDef, CfgError> {
    let dup = |p: &str| CfgError::new(EEXIST, format!("Found duplicate parameter '{p}' in MDT.\n").into_bytes());
    let mdt_name = match key_value(cfg, blk, b"mdt_name") {
        (None, _) => {
            logs::display(log, LVL_CRIT, "ChgLog config", b"WARNING: no 'mdt_name' provided in MDT block: using \
                default value 'MDT0000'");
            DEFAULT_MDT.to_vec()
        }
        (Some(_), false) => return Err(dup("mdt_name")),
        (Some(v), true) => {
            let v = crate::lexer::cstr(v);
            if v.len() >= MDT_NAME_MAX {
                return Err(CfgError::new(ENAMETOOLONG, cat!(b"MDT name '", v,
                    format!("' is too long (max length={MDT_NAME_MAX})"))));
            }
            if !v.starts_with(b"MDT") {
                return Err(CfgError::inval(cat!(b"Invalid MDT name '", v, b"'. \"MDT<index>\" expected")));
            }
            v.to_vec()
        }
    };
    let reader_id = match key_value(cfg, blk, b"reader_id") {
        (None, _) => {
            logs::display(log, LVL_CRIT, "ChgLog config", b"WARNING: no 'reader_id' provided in MDT block: using \
                default value 'cl1'");
            DEFAULT_READER.to_vec()
        }
        (Some(_), false) => return Err(dup("reader_id")),
        (Some(v), true) => {
            let v = crate::lexer::cstr(v);
            // (C checked the length against MDT_NAME_MAX, 32, and copied
            // ids of 16 to 31 bytes past the end of its 16-byte buffer)
            if v.len() >= READER_ID_MAX {
                return Err(CfgError::new(ENAMETOOLONG, cat!(b"Client id '", v,
                    format!("' is too long (max length={READER_ID_MAX})"))));
            }
            v.to_vec()
        }
    };
    for w in h::unknown_parameters(cfg, blk, MDT_BLOCK, &["mdt_name", "reader_id"]) {
        logs::display(log, LVL_CRIT, "Config Check", &w);
    }
    Ok(MdtDef { mdt_name, reader_id })
}

/// ENAMETOOLONG
const ENAMETOOLONG: i32 = 36;

/// cl_reader_read_cfg
pub fn read_chglog(cfg: &Config, log: &LogState) -> Result<ChglogConfig, CfgError> {
    let mut c = ChglogConfig::default();
    let b = match h::get_block(cfg, CHGLOG) {
        Ok(b) => b,
        Err(e) if e.rc == ENOENT => return Ok(c),
        Err(e) => return Err(e),
    };
    // read_scalar_params, in the table's order
    let pn = h::POSITIVE | h::NOT_NULL;
    if let Some(v) = optional(h::get_bool(cfg, b, CHGLOG, b"force_polling", 0, false), 0)? {
        c.force_polling = v;
    }
    if let Some(v) = optional(h::get_duration(cfg, b, CHGLOG, b"polling_interval", pn, false), pn)? {
        c.polling_interval = v;
    }
    if let Some(v) = optional(h::get_int(cfg, b, CHGLOG, b"batch_ack_count", pn, false), pn)? {
        c.batch_ack_count = v as i32;
    }
    if let Some(v) = optional(h::get_int(cfg, b, CHGLOG, b"queue_max_size", pn, false), pn)? {
        c.queue_max_size = v as i32;
    }
    if let Some(v) = optional(h::get_duration(cfg, b, CHGLOG, b"queue_max_age", pn, false), pn)? {
        c.queue_max_age = v;
    }
    if let Some(v) = optional(h::get_duration(cfg, b, CHGLOG, b"queue_check_interval", pn, false), pn)? {
        c.queue_check_interval = v;
    }
    let p = h::POSITIVE;
    if let Some(v) = optional(h::get_int64(cfg, b, CHGLOG, b"commit_update_max_delta", p, false), p)? {
        c.commit_update_max_delta = v as i64;
    }
    if let Some(v) = optional(h::get_duration(cfg, b, CHGLOG, b"commit_update_max_delay", p, false), p)? {
        c.commit_update_max_delay = v;
    }
    if let Some(v) = optional(h::get_bool(cfg, b, CHGLOG, b"mds_has_lu543", 0, false), 0)? {
        c.mds_has_lu543 = v;
    }
    if let Some(v) = optional(h::get_bool(cfg, b, CHGLOG, b"mds_has_lu1331", 0, false), 0)? {
        c.mds_has_lu1331 = v;
    }
    // the MDT blocks: the first replaces the default
    let mut defs: Vec<MdtDef> = Vec::new();
    for item in access::content(b) {
        if access::kind(item) != Kind::Block {
            continue;
        }
        let name = access::name(item).unwrap_or(b"");
        if !crate::cvt::eq_nocase(name, MDT_BLOCK) {
            return Err(CfgError::inval(cat!(b"Unknown sub-block '", crate::lexer::cstr(name),
                format!("' in ChangeLog block, line {}", access::line(item)))));
        }
        defs.push(parse_mdt_block(cfg, item, log)?);
    }
    if !defs.is_empty() {
        c.mdt_def = defs;
    }
    let allowed = ["force_polling", "polling_interval", "batch_ack_count", "queue_max_size", "queue_max_age",
                   "queue_check_interval", "commit_update_max_delay", "commit_update_max_delta", "mds_has_lu543",
                   "mds_has_lu1331", "MDT"];
    for w in h::unknown_parameters(cfg, b, CHGLOG, &allowed) {
        logs::display(log, LVL_CRIT, "Config Check", &w);
    }
    Ok(c)
}

impl ChglogConfig {
    /// What rust/difftest/c/cfgload.c prints for the module
    pub fn dump(&self) -> Vec<u8> {
        let mut o = format!("chglog force_polling={} polling_interval={} batch_ack_count={} queue_max_size={} queue_max_age={} \
            queue_check_interval={} commit_update_max_delay={} commit_update_max_delta={} mds_has_lu543={} \
            mds_has_lu1331={} mdt_count={}", self.force_polling as i32, self.polling_interval, self.batch_ack_count,
            self.queue_max_size, self.queue_max_age, self.queue_check_interval, self.commit_update_max_delay,
            self.commit_update_max_delta, self.mds_has_lu543 as i32, self.mds_has_lu1331 as i32, self.mdt_def.len())
            .into_bytes();
        for m in &self.mdt_def {
            o.extend_from_slice(b" mdt=");
            crate::modules::esc(&mut o, &m.mdt_name);
            o.push(b',');
            crate::modules::esc(&mut o, &m.reader_id);
        }
        o.push(b'\n');
        o
    }

    /// cl_reader_reload_cfg: what a reload logs, the new values taken
    /// where they can change (the MDTs and the LU options cannot).
    /// `file` is the file's values as last read: C compared the file's
    /// `mds_has_lu543` and `mds_has_lu1331` with the running values,
    /// which the readers set to true on the first records that show the
    /// fixes, so every reload after that reported both as changed in the
    /// file (stage 5d, a C bug fixed)
    pub fn reload(&mut self, new: &ChglogConfig, file: &ChglogConfig, log: &LogState) {
        const TAG: &str = "ChgLogCfg";
        let updt = |name: &str, a: String, b: String| logs::display(log, LVL_EVENT, TAG,
            format!("ChangeLog::{name} updated: {a}->{b}").as_bytes());
        let fixed = |name: &str| logs::display(log, LVL_MAJOR, TAG,
            format!("{name} changed in config file, but cannot be modified dynamically").as_bytes());
        let yn = |b: bool| if b { "yes" } else { "no" }.to_string();
        if new.force_polling != self.force_polling {
            updt("force_polling", yn(self.force_polling), yn(new.force_polling));
            self.force_polling = new.force_polling;
        }
        macro_rules! scalar {
            ($f:ident) => {
                if new.$f != self.$f {
                    updt(stringify!($f), self.$f.to_string(), new.$f.to_string());
                    self.$f = new.$f;
                }
            };
        }
        scalar!(polling_interval);
        // (%u: the int's bits as unsigned)
        if new.batch_ack_count != self.batch_ack_count {
            updt("batch_ack_count", (self.batch_ack_count as u32).to_string(), (new.batch_ack_count as u32).to_string());
            self.batch_ack_count = new.batch_ack_count;
        }
        if new.queue_max_size != self.queue_max_size {
            updt("queue_max_size", (self.queue_max_size as u32).to_string(), (new.queue_max_size as u32).to_string());
            self.queue_max_size = new.queue_max_size;
        }
        scalar!(queue_max_age);
        scalar!(queue_check_interval);
        // (PRIu64)
        if new.commit_update_max_delta != self.commit_update_max_delta {
            updt("commit_update_max_delta", (self.commit_update_max_delta as u64).to_string(),
                 (new.commit_update_max_delta as u64).to_string());
            self.commit_update_max_delta = new.commit_update_max_delta;
        }
        scalar!(commit_update_max_delay);
        if new.mds_has_lu543 != file.mds_has_lu543 {
            fixed("ChangeLog::mds_has_lu543");
        }
        if new.mds_has_lu1331 != file.mds_has_lu1331 {
            fixed("ChangeLog::mds_has_lu1331");
        }
        if new.mdt_def.len() != self.mdt_def.len() {
            fixed("ChangeLog::MDT count");
        } else {
            for (a, b) in new.mdt_def.iter().zip(&self.mdt_def) {
                if a.mdt_name != b.mdt_name {
                    fixed("ChangeLog::MDT::mdt_name");
                }
                if a.reader_id != b.reader_id {
                    fixed("ChangeLog::MDT::reader_id");
                }
            }
        }
    }
}
