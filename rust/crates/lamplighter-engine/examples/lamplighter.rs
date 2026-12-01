// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/robinhood/rbh_daemon.c (main, for
// --scan --once) (Copyright (C) CEA/DAM, CeCILL-C).

//! The daemon's one-shot scan, for the side-by-side tests of stage 5b
//! (rust/difftest/scantest.py): `--scan[=DIR] --once [--no-gc] -f FILE`.
//! Test-only: nothing installs it, and the C daemon stays the engine
//! until the whole daemon is Rust (doc/RUST-PLAN.md).

use std::io::Write;
use std::os::unix::ffi::OsStrExt;

use lamplighter_config::cat;
use lamplighter_config::load::load;
use lamplighter_config::logs::{self, LVL_CRIT, LVL_DEBUG, LVL_MAJOR, LVL_VERB};
use lamplighter_engine::pipeline::Pipeline;
use lamplighter_engine::scan::Scanner;
use lamplighter_listmgr::fsinfo::FsInfo;
use lamplighter_listmgr::lmgr::{check_last_fs, Lmgr};
use lamplighter_listmgr::schema::Schema;
use lamplighter_tools::lmgr_err2str;

const MAIN_TAG: &str = "Main";

fn usage() -> ! {
    eprintln!("usage: lamplighter --scan[=DIR] --once [--no-gc] -f FILE");
    std::process::exit(2);
}

fn main() {
    let args: Vec<Vec<u8>> = std::env::args_os().map(|a| a.as_bytes().to_vec()).collect();
    let (mut scan, mut once, mut nogc) = (false, false, false);
    let mut partial: Option<Vec<u8>> = None;
    let mut config: Option<Vec<u8>> = None;
    let mut i = 1;
    while i < args.len() {
        let a = &args[i];
        if a == b"--scan" || a == b"-S" {
            scan = true;
        } else if let Some(p) = a.strip_prefix(b"--scan=").or_else(|| {
            a.strip_prefix(b"--partial-scan=").map(|p| {
                eprintln!("Warning: --partial-scan is deprecated. Use '--scan=<dir>' instead.");
                p
            })
        }) {
            scan = true;
            once = true;
            let mut p = p.to_vec();
            p.truncate(4095);
            // clean the final slash
            if p.len() > 1 && p.last() == Some(&b'/') {
                p.pop();
            }
            partial = Some(p);
        } else if a == b"--once" || a == b"-O" {
            once = true;
        } else if a == b"--no-gc" {
            nogc = true;
        } else if a == b"-f" {
            i += 1;
            config = Some(args.get(i).cloned().unwrap_or_else(|| usage()));
        } else if let Some(f) = a.strip_prefix(b"--config-file=") {
            config = Some(f.to_vec());
        } else {
            usage();
        }
        i += 1;
    }
    let (Some(config), true, true) = (config, scan, once) else { usage() };

    // the modules a scan loads (action2parsing_mask)
    let wanted = ["global", "log", "updt", "lmgr", "entryproc", "fsscan", "policies", "smi"];
    let loaded = match load(&config, &wanted) {
        Ok(l) => l,
        Err(e) => {
            let _ = std::io::stderr().write_all(&cat!(b"Error reading configuration file '", config, b"': ", e.0, b"\n"));
            std::process::exit(1);
        }
    };
    let mut log = loaded.log_state.clone();
    log.initialize(b"lamplighter");
    let g = loaded.global.as_ref().expect("General");
    let lmgr_cfg = loaded.lmgr.as_ref().expect("ListManager");
    let ep = loaded.entryproc.as_ref().expect("EntryProcessor");
    let fsscan = loaded.fsscan.as_ref().expect("FS_Scan");
    let pols = loaded.policies.as_ref().expect("policies");
    let updt = loaded.updt.as_ref().expect("db_update_params");

    // not translated yet: refuse rather than scan differently
    for smi in &loaded.registry.instances {
        if matches!(smi.sm.name, "backup" | "lhsm" | "shook") {
            eprintln!("lamplighter (Rust, test-only): the '{}' status manager's scan-time code is not translated yet \
                (stage 5b.4)", smi.sm.name);
            std::process::exit(95);
        }
    }
    if fsscan.completion_command.is_some() {
        eprintln!("lamplighter (Rust, test-only): completion_command is not translated yet");
        std::process::exit(95);
    }

    let fs = match FsInfo::init(&log, g) {
        Ok(f) => f,
        Err(rc) => std::process::exit(rc),
    };
    let mut schema = Schema::new(&loaded.registry, g.uid_gid_as_numbers, g.lustre_projid);
    schema.fs_path = g.fs_path.clone();
    schema.root_id = fs.root_id;
    let rc = lamplighter_listmgr::init::init_report_only(lmgr_cfg, &mut schema, &log);
    if rc != 0 {
        logs::display(&log, LVL_CRIT, MAIN_TAG, format!("Error initializing list manager: {} ({rc})", lmgr_err2str(rc)).as_bytes());
        std::process::exit(rc);
    }
    logs::display(&log, LVL_VERB, MAIN_TAG, b"ListManager successfully initialized");
    if check_last_fs(lmgr_cfg, g, &fs, &log) != 0 {
        std::process::exit(1);
    }
    let lmgr = match Lmgr::init_access(lmgr_cfg, &log) {
        Ok(l) => l,
        Err(rc) => {
            logs::display(&log, LVL_CRIT, MAIN_TAG, format!("Error {rc} initializing EntryProcessor pipeline").as_bytes());
            std::process::exit(rc);
        }
    };
    let mut pipe = Pipeline::new(log.clone(), &schema, pols, updt, ep, g.fs_path.clone(), fs.root_id,
        g.uid_gid_as_numbers, lmgr);
    pipe.sm_cfgs = loaded.smi.clone().unwrap_or_default();
    logs::display(&log, LVL_VERB, MAIN_TAG, b"EntryProcessor successfully initialized");

    // FSScan_Start
    if let Some(p) = &partial {
        if !p.starts_with(&g.fs_path) {
            logs::display(&log, LVL_CRIT, lamplighter_engine::FSSCAN_TAG,
                &cat!(b"ERROR scan root ", p, b" is not under fs root ", g.fs_path));
            logs::display(&log, LVL_CRIT, MAIN_TAG, format!("Error {} initializing FS Scan module", libc::EINVAL).as_bytes());
            std::process::exit(libc::EINVAL);
        }
    }
    let mut scanner = Scanner::new(log.clone(), g, fsscan, lmgr_cfg, fs.fs_key, fs.dev_id, partial, nogc);
    logs::display(&log, LVL_VERB, MAIN_TAG, b"FS Scan module successfully initialized");
    let rc = scanner.run(&mut pipe);
    if rc != 0 {
        logs::display(&log, LVL_CRIT, lamplighter_engine::FSSCAN_TAG, format!("Error {rc} checking FS Scan status").as_bytes());
    }
    logs::display(&log, LVL_MAJOR, MAIN_TAG, b"FS Scan finished");
    logs::display(&log, LVL_DEBUG, lamplighter_engine::ENTRYPROC_TAG, b"EntryProcessor shutdown mode: FLUSH");
    pipe.terminate();
    logs::display(&log, LVL_MAJOR, MAIN_TAG, b"All tasks done! Exiting.");
    std::process::exit(0);
}
