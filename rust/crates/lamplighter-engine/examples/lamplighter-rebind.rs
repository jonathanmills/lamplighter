// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/robinhood/rbh_rebind.c (Copyright (C)
// CEA/DAM, CeCILL-C).

//! lamplighter-rebind (stage 7): bind an entry of the filesystem to
//! another copy in the archive or backend (the status manager's undelete,
//! "already recovered"): `<old_bk_id> <new_bk_id> <new_path> [new_fid]`,
//! the identifiers as `<attr>=<value>` (fid=, uuid=, backend_path=...).

#[path = "shared/undel.rs"]
mod undel;

use lamplighter_config::attrs::ATTR_INDEX_FULLPATH;
use lamplighter_config::boolexpr::{attr_value_from_strings, AttrValue, Ctx, Value};
use lamplighter_config::cat;
use lamplighter_config::logs::{self, LVL_CRIT};
use lamplighter_engine::undelete::{undelete, RecovStatus, UndelEnv};
use lamplighter_listmgr::attrset::AttrSet;
use lamplighter_listmgr::fsinfo::EntryId;
use lamplighter_listmgr::schema::Schema;
use undel::eprint;

const LOGTAG: &str = "Rebind";
const HELP: &str = "\x1b[1mUsage:\x1b[m %s [options] <old_bk_id> <new_bk_id> <new_path> [new_fid]\n\n<old_bk_id>: old backend identifier specified as <attr>=<value>\n             e.g. fid=0x:x:x, uuid=xxxx, backend_path=/x/y\n<new_bk_id>: new backend identifier specified as <attr>=<value>\n             e.g. fid=0x:y:y, uuid=yyyy, backend_path=/x/z\n<new_path>: path in the filesystem where the new entry is (or will be) located.\n<new_fid>: by default, new_fid is taken as the current fid of new_path \n           but it might be different\n\n\x1b[1mModule option:\x1b[m\n    \x1b[1m--status-mgr\x1b[m \x1b[4mstatusmgr\x1b[0m, \x1b[1m-s\x1b[m \x1b[4mstatusmgr\x1b[0m\n\n\x1b[1mConfig file options:\x1b[m\n    \x1b[1m-f\x1b[m \x1b[4mfile\x1b[0m, \x1b[1m--config-file=\x1b[m\x1b[4mfile\x1b[0m\n        Path to configuration file (or short name).\n\n\x1b[1mMiscellaneous options:\x1b[m\n    \x1b[1m-l\x1b[m \x1b[4mlevel\x1b[0m, \x1b[1m--log-level=\x1b[m\x1b[4mlevel\x1b[0m\n        Force the log verbosity level (overides configuration value).\n        Allowed values: CRIT, MAJOR, EVENT, VERB, DEBUG, FULL.\n    \x1b[1m-h\x1b[m, \x1b[1m--help\x1b[m\n        Display a short help about command line options.\n    \x1b[1m-V\x1b[m, \x1b[1m--version\x1b[m\n        Display version info\n";
const SM_NAME_MAX: usize = 128;

/// read_fid: "[<fid>]" or "<fid>"
fn read_fid(log: &lamplighter_config::logs::LogState, s: &[u8]) -> Result<EntryId, i32> {
    let inner = if s.first() == Some(&b'[') {
        // sscanf("[" SFID "]"): the closing bracket is not checked
        &s[1..]
    } else {
        s
    };
    EntryId::scan_sfid(inner).ok_or_else(|| {
        logs::display(log, LVL_CRIT, LOGTAG, &cat!(b"Unexpected format for fid ", s));
        -libc::EINVAL
    })
}

/// recov_status2str
fn status2str(st: RecovStatus) -> &'static str {
    match st {
        RecovStatus::FileOk => "OK",
        RecovStatus::FileDelta => "previous version",
        RecovStatus::FileEmpty => "OK (empty file)",
        RecovStatus::NonFile => "OK (non file)",
        RecovStatus::NoBackup => "no backup",
        RecovStatus::Error => "ERROR",
    }
}

/// parse_bk_id: "<attr>=<value>" into the attributes (or the FID)
fn parse_bk_id(env: &UndelEnv, smi: u32, a: &mut AttrSet, s: &[u8], id: &mut Option<EntryId>) -> Result<(), i32> {
    let Some(eq) = s.iter().position(|&c| c == b'=') else {
        eprint(&cat!(b"Invalid attr format '", s, b"': expected <attr>=<value>\n"));
        return Err(-libc::EINVAL);
    };
    let attr = &s[..eq.min(127)];
    let val = &s[eq + 1..];
    if attr.eq_ignore_ascii_case(b"id") || attr.eq_ignore_ascii_case(b"fid") {
        *id = Some(read_fid(env.log, val)?);
        return Ok(());
    }
    let ctx = Ctx { reg: env.schema.reg, log: env.log, uid_gid_as_numbers: env.numbers, smi: Some(smi), lenient: false };
    match attr_value_from_strings(&ctx, attr, val) {
        Err((rc, msg)) => {
            logs::display(env.log, LVL_CRIT, "set_attr_value_from_strings", &msg);
            Err(rc)
        }
        Ok(AttrValue::Status(i, v)) => {
            let k = i as usize;
            if a.status.len() <= k {
                a.status.resize(k + 1, None);
            }
            a.status[k] = Some(v);
            a.mask.set_index(lamplighter_config::attrs::ATTR_INDEX_FLG_STATUS | i);
            Ok(())
        }
        Ok(AttrValue::Info(i, v)) => {
            let text = match v {
                Value::Str(s) | Value::Unresolved(s) => s,
                Value::Size(n) => n.to_string().into_bytes(),
                Value::Int(n) => n.to_string().into_bytes(),
                Value::Duration(n) => n.to_string().into_bytes(),
                Value::Type(n) => n.to_string().into_bytes(),
            };
            let k = i as usize;
            if a.sm_info.len() <= k {
                a.sm_info.resize(k + 1, None);
            }
            a.sm_info[k] = Some(text);
            a.mask.set_index(lamplighter_config::attrs::ATTR_INDEX_FLG_SMINFO | i);
            Ok(())
        }
    }
}

/// rebind_helper
fn rebind(env: &UndelEnv, smi: u32, old_bk: &[u8], new_bk: &[u8], new_path: &[u8], new_fid: Option<&[u8]>) -> i32 {
    let log = env.log;
    let cp = std::ffi::CString::new(lamplighter_config::cstr(new_path)).unwrap_or_default();
    // SAFETY: realpath(3) allocates the result, freed below
    let real = unsafe { libc::realpath(cp.as_ptr(), std::ptr::null_mut()) };
    if real.is_null() {
        let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        logs::display(log, LVL_CRIT, LOGTAG, &cat!(b"Error in realpath(", new_path,
            format!("): {}", lamplighter_engine::strerror(e)).as_bytes()));
        return -e;
    }
    // SAFETY: the string realpath returned, then freed
    let full = unsafe {
        let v = std::ffi::CStr::from_ptr(real).to_bytes().to_vec();
        libc::free(real as *mut libc::c_void);
        v
    };
    if full.len() >= 4096 {
        logs::display(log, LVL_CRIT, LOGTAG, b"Path length is too long!");
        return -libc::ENAMETOOLONG;
    }
    let (mut old, mut new) = (AttrSet::default(), AttrSet::default());
    new.fullpath = full.clone();
    new.mask.set_index(ATTR_INDEX_FULLPATH);
    old.fullpath = full;
    old.mask.set_index(ATTR_INDEX_FULLPATH);
    let fid = match new_fid.filter(|f| !f.is_empty()) {
        Some(f) => read_fid(log, f),
        None => env.fs.path2id(log, new_path),
    };
    let mut new_id = match fid {
        Ok(id) => id,
        Err(rc) => return rc,
    };
    lamplighter_tools::Out::new().write(&cat!(b"Rebinding '", new_path, format!("' ({}) from '", new_id.to_str())
        .as_bytes(), old_bk, b"' to '", new_bk, b"'...\n"));
    let mut old_id = None;
    if parse_bk_id(env, smi, &mut old, old_bk, &mut old_id).is_err() {
        return -libc::EINVAL;
    }
    let mut nid = Some(new_id);
    if parse_bk_id(env, smi, &mut new, new_bk, &mut nid).is_err() {
        return -libc::EINVAL;
    }
    new_id = nid.unwrap_or(new_id);
    let st = undelete(env, smi, old_id.as_ref(), &old, &mut new_id, &mut new, true);
    lamplighter_tools::Out::new().flush();
    eprint(&cat!(b"Rebind status for '", lamplighter_config::cstr(&new.fullpath), b"': ", status2str(st), b"\n"));
    if st == RecovStatus::NoBackup || st == RecovStatus::Error { -1 } else { 0 }
}

fn main() {
    let args: Vec<Vec<u8>> = std::env::args_os().map(|a| { use std::os::unix::ffi::OsStrExt; a.as_bytes().to_vec() })
        .collect();
    let bin = String::from_utf8_lossy(args[0].rsplit(|&c| c == b'/').next().unwrap_or(&args[0])).into_owned();
    let mut opt = undel::Getopt::new(&args, "f:l:hVs:", &[("config-file", 1, b'f'), ("log-level", 1, b'l'),
        ("statusmgr", 1, b's'), ("status-mgr", 1, b's'), ("help", 0, b'h'), ("version", 0, b'V')]);
    let help = || print!("{}", HELP.replacen("%s", &bin, 1));
    let (mut sm_name, mut config, mut forced) = (Vec::new(), Vec::new(), None);
    while let Some((c, arg)) = opt.next() {
        match c {
            b'f' => {
                config = arg;
                config.truncate(1023);
            }
            b'l' => forced = Some(undel::log_level(&arg)),
            b's' => {
                if !sm_name.is_empty() {
                    eprint(&cat!(b"WARNING: only a single status manager is expected on command line. '", arg,
                        b"' ignored.\n"));
                } else {
                    sm_name = arg;
                    sm_name.truncate(SM_NAME_MAX);
                }
            }
            b'h' => {
                help();
                std::process::exit(0);
            }
            b'V' => {
                print!("{}", lamplighter_common::build::version_banner(Some("rebind tool")));
                std::process::exit(0);
            }
            _ => {
                help();
                std::process::exit(1);
            }
        }
    }
    let ops = opt.operands();
    if ops.len() < 3 {
        eprint(b"Error: missing arguments on command line.\n");
        help();
        std::process::exit(1);
    } else if ops.len() > 4 {
        eprint(b"Error: too many arguments on command line.\n");
        help();
        std::process::exit(1);
    }
    let s = undel::start(&bin, &config, forced, true, Some(1));
    let smi = match undel::load_smi(&s, &sm_name) {
        Ok(i) => i,
        Err(_) => std::process::exit(1),
    };
    let loaded = s.loaded;
    let g = loaded.global.as_ref().expect("General");
    let schema = Box::leak(Box::new(Schema::new(&loaded.registry, g.uid_gid_as_numbers, g.lustre_projid)));
    schema.fs_path = g.fs_path.clone();
    schema.root_id = s.fs.root_id;
    let fs_path = lamplighter_config::cstr(&g.fs_path).to_vec();
    let fsname = s.fs.fsname.clone();
    let env = UndelEnv { log: &s.log, schema, sm_cfgs: loaded.smi.as_deref().unwrap_or(&[]), fs: &s.fs,
        fs_path: &fs_path, fsname: &fsname, cfg_path: &s.config, numbers: g.uid_gid_as_numbers,
        only_atime: lamplighter_config::reload::setting::last_access_only_atime(g.last_access_only_atime) };
    let rc = rebind(&env, smi, &ops[0], &ops[1], &ops[2], ops.get(3).map(|v| v.as_slice()));
    std::process::exit(if rc != 0 { 1 } else { 0 });
}
