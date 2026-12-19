// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/cfg_parsing/rbh_cfg.c
// (Copyright (C) CEA/DAM, CeCILL-C).

//! rbh_cfg_load(): parse the file, then load each module in order (its
//! defaults, its reader, then apply it). A reader's error stops loading
//! with "Error <rc> reading <module> configuration:\n<message>". The Log
//! module, once applied, changes how later warnings are displayed.

use crate::access::Config;
use crate::cat;
use crate::helpers::CfgError;
use crate::logs::LogState;
use crate::modules::{self, GlobalConfig, LmgrConfig, LogConfig, UpdtParams};
use crate::policies::{self, Policies};
use crate::smi::Registry;

/// The settings the modules produced (the C code's globals).
#[derive(Default)]
pub struct Loaded {
    pub global: Option<GlobalConfig>,
    pub log: Option<LogConfig>,
    pub updt: Option<UpdtParams>,
    pub lmgr: Option<LmgrConfig>,
    /// the EntryProcessor and FS_Scan modules (the daemon's, stage 5b)
    pub entryproc: Option<crate::scancfg::EntryProcConfig>,
    pub fsscan: Option<crate::scancfg::FsScanConfig>,
    /// the ChangeLog module (builds with changelogs, stage 5c)
    pub chglog: Option<crate::chglogcfg::ChglogConfig>,
    /// the policy definitions only (stage 2a.3: "defs")
    pub defs: Option<Policies>,
    /// the whole policies module (stage 2a.4)
    pub policies: Option<Policies>,
    /// the status managers' configurations (stage 2a.4)
    pub smi: Option<Vec<crate::smcfg::SmConfig>>,
    /// the policies' run configurations (stage 6a)
    pub runcfg: Option<Vec<crate::runcfg::RunConfig>>,
    /// loaded modules and status manager instances (process-wide in C)
    pub registry: Registry,
    /// log_config as the C code would hold it (initial value, then Log's)
    pub log_state: LogState,
    /// the parsed file (LoadOptions::keep_items)
    pub items: Option<Vec<crate::tree::Item>>,
}

/// The modules, in rbh_cfg.c's order, with the C module names.
pub const MODULES: &[(&str, &str)] = &[("global", "global"), ("log", "logs"), ("updt", "updt params"), ("lmgr", "list manager"),
                                       ("entryproc", "entry processor"), ("fsscan", "FS scan"), ("chglog", "changelog reader"), ("defs", "policies"), ("policies", "policies"), ("smi", "status managers"),
                                       ("runcfg", "policy run")];

/// Why loading failed: rbh_cfg_load's message.
pub struct LoadError(pub Vec<u8>);

/// The modules every tool loads (rbh_cfg_load with mask 0).
pub const ALWAYS: &[&str] = &["global", "log", "updt", "lmgr", "policies", "smi"];

/// Load the named modules (a subset of MODULES, in that order) from a file.
pub fn load(path: &[u8], wanted: &[&str]) -> Result<Loaded, LoadError> {
    load_with(path, wanted, &LoadOptions::default())
}

/// How a tool loads its configuration.
#[derive(Clone, Debug, Default)]
pub struct LoadOptions {
    /// force_debug_level (a -l option): the Log module keeps it
    pub forced_level: Option<i32>,
    /// read-only tools (decided 2026-11-30, doc/RUST-PLAN.md): an unknown
    /// user or group in a condition is reported, not fatal
    pub lenient: bool,
    /// for the side-by-side tests only: cut every parsed value to this
    /// many bytes, as C's parser did (1023), to compare with C an input
    /// with longer values. The tools never set it.
    pub c_value_cut: Option<usize>,
    /// keep the parsed file in Loaded::items (`--list-policies`)
    pub keep_items: bool,
}

/// Load the named modules, as a tool with these options does.
pub fn load_with(path: &[u8], wanted: &[&str], opts: &LoadOptions) -> Result<Loaded, LoadError> {
    let parsed = crate::parse_file(path);
    // the parser's warnings (undefined variables) print as the C parser does
    for w in &parsed.warnings {
        use std::io::Write;
        let _ = std::io::stderr().write_all(w);
    }
    let mut items = match parsed.result {
        Ok(items) => items,
        Err(crate::ParseError::Syntax(m)) => return Err(LoadError(m)),
        Err(crate::ParseError::Fatal(m)) => {
            eprintln!("{m}");
            std::process::exit(2);
        }
    };
    if let Some(max) = opts.c_value_cut {
        crate::tree::cut_values(&mut items, max);
    }
    let cfg = Config::new(items);
    let mut out = Loaded::default();
    if let Some(l) = opts.forced_level {
        out.log_state.set_debug_level(l);
    }
    for (key, cname) in MODULES {
        if !wanted.contains(key) {
            continue;
        }
        let state = out.log_state.clone();
        crate::logs::display(&state, crate::logs::LVL_DEBUG, "CfgLoader", format!("Loading {cname} config").as_bytes());
        let r: Result<(), CfgError> = match *key {
            "global" => modules::read_global(&cfg, &state).map(|c| out.global = Some(c)),
            "log" => modules::read_log(&cfg, &state).map(|c| {
                out.log_state = LogState::new(opts.forced_level.unwrap_or(c.debug_level), c.log_process, c.log_host);
                out.log = Some(c);
            }),
            "updt" => modules::read_updt(&cfg, &state).map(|c| out.updt = Some(c)),
            "lmgr" => modules::read_lmgr(&cfg, &state).map(|c| out.lmgr = Some(c)),
            "entryproc" => {
                // lmgr_parallel_batches(): batches in parallel without accounting
                let parallel = !out.lmgr.as_ref().map_or(true, |l| l.acct);
                crate::scancfg::read_entry_proc(&cfg, &state, parallel).map(|c| out.entryproc = Some(c))
            }
            "fsscan" => {
                let numbers = out.global.as_ref().map_or(false, |g| g.uid_gid_as_numbers);
                crate::scancfg::read_fs_scan(&cfg, &out.registry, &state, numbers).map(|c| out.fsscan = Some(c))
            }
            "chglog" => crate::chglogcfg::read_chglog(&cfg, &state).map(|c| out.chglog = Some(c)),
            "defs" => {
                // global_config as the General module set it (its default otherwise)
                let numbers = out.global.as_ref().map_or(false, |g| g.uid_gid_as_numbers);
                let env = policies::Env { log: &state, uid_gid_as_numbers: numbers, lenient: opts.lenient };
                policies::read_definitions(&cfg, &mut out.registry, &env).map(|p| out.defs = Some(p))
            }
            "policies" => {
                let numbers = out.global.as_ref().map_or(false, |g| g.uid_gid_as_numbers);
                let env = policies::Env { log: &state, uid_gid_as_numbers: numbers, lenient: opts.lenient };
                policies::read_policies(&cfg, &mut out.registry, &env).map(|p| out.policies = Some(p))
            }
            "smi" => crate::smcfg::read_all(&cfg, &mut out.registry, &state).map(|c| out.smi = Some(c)),
            "runcfg" => {
                // (C sizes the module by the policies read before it)
                let pols = out.policies.clone().or_else(|| out.defs.clone()).unwrap_or_default();
                crate::runcfg::read_run_configs(&cfg, &pols, &mut out.registry, &state).map(|c| out.runcfg = Some(c))
            }
            _ => unreachable!(),
        };
        if let Err(e) = r {
            return Err(LoadError(cat!(format!("Error {} reading {} configuration:\n", e.rc, cname), e.msg)));
        }
    }
    if opts.keep_items {
        out.items = Some(cfg.items);
    }
    Ok(out)
}
