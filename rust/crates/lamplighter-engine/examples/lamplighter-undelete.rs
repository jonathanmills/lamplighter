// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/robinhood/rbh_undelete.c (Copyright (C)
// CEA/DAM, CeCILL-C).

//! lamplighter-undelete (stage 7): list the entries removed from the
//! filesystem that a status manager keeps a copy of (SOFT_RM), or bring
//! them back (--restore): lhsm imports a file again as released and binds
//! it to its copy in the archive, backup copies it back from its backend.
//! An operand selects one entry (its FID) or a directory.

#[path = "shared/undel.rs"]
mod undel;

use lamplighter_config::attrs::*;
use lamplighter_config::cat;
use lamplighter_config::logs::{self, LVL_CRIT, LVL_DEBUG};
use lamplighter_engine::undelete::{undelete, RecovStatus, UndelEnv, RS_COUNT};
use lamplighter_listmgr::attrset::AttrSet;
use lamplighter_listmgr::filter::{Cmp, FValue, Filter};
use lamplighter_listmgr::fsinfo::EntryId;
use lamplighter_listmgr::get::RmList;
use lamplighter_listmgr::lmgr::{check_last_fs, Lmgr};
use lamplighter_listmgr::rc::{DB_NOT_EXISTS, DB_SUCCESS};
use lamplighter_listmgr::schema::Schema;
use lamplighter_tools::display::Display;
use lamplighter_tools::{lmgr_err2str, Out};
use undel::eprint;

const LOGTAG: &str = "Undelete";
const HELP: &str = "\x1b[1mUsage:\x1b[m %s [options] [<path>|<fid>]\n\n\x1b[1mActions:\x1b[m\n    \x1b[1m--list\x1b[m, \x1b[1m-L\x1b[m\n        List removed entries in the given directory.\n    \x1b[1m--restore\x1b[m, \x1b[1m-R\x1b[m\n        Restore removed entries in the given directory.\n\n\x1b[1mModule option:\x1b[m\n    \x1b[1m--status-mgr\x1b[m \x1b[4mstatusmgr\x1b[0m, \x1b[1m-s\x1b[m \x1b[4mstatusmgr\x1b[0m\n\n\x1b[1mConfig file options:\x1b[m\n    \x1b[1m-f\x1b[m \x1b[4mfile\x1b[0m, \x1b[1m--config-file=\x1b[m\x1b[4mfile\x1b[0m\n        Path to configuration file (or short name).\n\n\x1b[1mMiscellaneous options:\x1b[m\n    \x1b[1m-l\x1b[m \x1b[4mlevel\x1b[0m, \x1b[1m--log-level=\x1b[m\x1b[4mlevel\x1b[0m\n        Force the log verbosity level (overides configuration value).\n        Allowed values: CRIT, MAJOR, EVENT, VERB, DEBUG, FULL.\n    \x1b[1m-h\x1b[m, \x1b[1m--help\x1b[m\n        Display a short help about command line options.\n    \x1b[1m-V\x1b[m, \x1b[1m--version\x1b[m\n        Display version info\n";
/// SM_NAME_MAX
const SM_NAME_MAX: usize = 128;
/// st_names[]
const ST_NAMES: [&str; RS_COUNT] = ["files", "old version", "empty files", "non-files", "no backup", "errors"];

#[derive(PartialEq, Eq, Clone, Copy)]
enum Action {
    None,
    List,
    Restore,
}

struct Tool<'a> {
    env: UndelEnv<'a>,
    lmgr: Lmgr,
    smi: u32,
    path_filter: Vec<u8>,
    counters: [u64; RS_COUNT],
    db_err: u64,
}

impl Tool<'_> {
    fn schema(&self) -> &Schema<'_> {
        self.env.schema
    }

    /// mk_path_filter: the entries at or below the path (a glob)
    fn path_filter(&self) -> Option<Filter> {
        if self.path_filter.is_empty() {
            return None;
        }
        let mut p = self.path_filter.clone();
        if p.last() == Some(&b'/') {
            p.pop();
        }
        // POSIX ERE characters that mean nothing in a glob are escaped,
        // then the glob's are translated
        let mut re = Vec::new();
        for &c in &p {
            if b".^$+(){}\\|".contains(&c) {
                re.push(b'\\');
            }
            match c {
                b'*' => re.extend_from_slice(b".*"),
                b'?' => re.push(b'.'),
                c => re.push(c),
            }
        }
        re.extend_from_slice(b"($|/.*)");
        let mut f = Filter::default();
        let _ = f.add(self.env.log, ATTR_INDEX_FULLPATH, Cmp::Rlike, FValue::Str(Some(re)), 0);
        Some(f)
    }

    /// is_id_filter: the operand is a FID
    fn id_filter(&self) -> Option<EntryId> {
        if self.path_filter.is_empty() { None } else { EntryId::scan_sfid(&self.path_filter) }
    }

    /// list_rm
    fn list_rm(&mut self, out: &mut Out) -> i32 {
        let list = [ATTR_INDEX_RM_TIME, lamplighter_tools::display::ATTR_INDEX_ID, ATTR_INDEX_TYPE, ATTR_INDEX_UID,
                    ATTR_INDEX_GID, ATTR_INDEX_SIZE, ATTR_INDEX_LAST_MOD, ATTR_INDEX_FLG_STATUS | self.smi,
                    ATTR_INDEX_FULLPATH];
        let numbers = self.env.numbers;
        let disp = Display { reg: self.env.schema.reg, numbers };
        disp.print_attr_list(out, false, &list, false, None);
        if let Some(id) = self.id_filter() {
            let mut a = AttrSet::default();
            for &i in &list {
                if i != lamplighter_tools::display::ATTR_INDEX_ID {
                    a.mask.set_index(i);
                }
            }
            let rc = lamplighter_listmgr::get::get_rm_entry(&mut self.lmgr, self.env.schema, &id, &mut a, numbers);
            if rc == DB_SUCCESS {
                disp.print_attr_values(out, 0, &list, &mut a, &id, false, None, None);
            } else if rc == DB_NOT_EXISTS {
                logs::display(self.env.log, LVL_CRIT, LOGTAG,
                    format!("{}: fid not found in deferred removal list", id.to_str()).as_bytes());
            } else {
                logs::display(self.env.log, LVL_CRIT, LOGTAG,
                    format!("ERROR {rc} in ListMgr_GetRmEntry({})", id.to_str()).as_bytes());
            }
            return rc;
        }
        let mut f = self.path_filter();
        let mut rm = match RmList::new(&mut self.lmgr, self.env.schema, f.as_mut(), None, numbers) {
            Ok(r) => r,
            Err(_) => {
                logs::display(self.env.log, LVL_CRIT, LOGTAG, b"ERROR: Could not retrieve removed entries from database.");
                return -1;
            }
        };
        while let Ok(Some((id, mut a))) = rm.next(&self.lmgr, self.env.schema, numbers) {
            disp.print_attr_values(out, 0, &list, &mut a, &id, false, None, None);
        }
        0
    }

    /// undelete_helper
    fn undelete_one(&mut self, out: &mut Out, id: &EntryId, a: &AttrSet) {
        out.write(&cat!(b"Restoring '", lamplighter_config::cstr(&a.fullpath), b"'..."));
        out.flush();
        let mut new_id = EntryId::default();
        let mut new = AttrSet::default();
        let st = undelete(&self.env, self.smi, Some(id), a, &mut new_id, &mut new, false);
        self.counters[st as usize] += 1;
        let ty = lamplighter_config::cstr(&a.type_);
        out.write(&match st {
            RecovStatus::FileOk => b"\t restore OK (file)\n".to_vec(),
            RecovStatus::FileDelta => b"\t restored previous version (file)\n".to_vec(),
            RecovStatus::FileEmpty => b"\t restore OK (empty file)\n".to_vec(),
            RecovStatus::NonFile => cat!(b"\t restore OK (", ty, b")\n"),
            RecovStatus::NoBackup => cat!(b"\t cannot restore ", ty, b" (no backup)\n"),
            RecovStatus::Error => b"\t ERROR\n".to_vec(),
        });
        if matches!(st, RecovStatus::FileOk | RecovStatus::FileDelta | RecovStatus::FileEmpty | RecovStatus::NonFile) {
            if lamplighter_listmgr::remove::soft_remove_discard(&mut self.lmgr, id).is_err() {
                self.db_err += 1;
                out.flush();
                eprint(format!("Error: could not remove previous id {} from database\n", id.to_str()).as_bytes());
            }
            lamplighter_engine::diffpipe::unset_readonly(&mut new.mask);
            match lamplighter_listmgr::write::insert(&mut self.lmgr, self.env.schema, &new_id, &new, true,
                                                     self.env.numbers) {
                Ok(()) => out.write(b"\tEntry successfully updated in the dabatase\n"),
                Err(rc) => {
                    self.db_err += 1;
                    out.flush();
                    eprint(format!("\tERROR {rc} inserting entry in the database\n").as_bytes());
                }
            }
        }
    }

    /// undelete
    fn undelete(&mut self, out: &mut Out) -> i32 {
        let sm = self.env.schema.reg.smi(self.smi);
        let mut mask = sm.softrm_table_mask;
        // POSIX_ATTR_MASK
        for i in [ATTR_INDEX_SIZE, ATTR_INDEX_BLOCKS, ATTR_INDEX_UID, ATTR_INDEX_GID, ATTR_INDEX_LAST_ACCESS,
                  ATTR_INDEX_LAST_MOD, ATTR_INDEX_TYPE, ATTR_INDEX_MODE, ATTR_INDEX_NLINK, ATTR_INDEX_LAST_MDCHANGE] {
            mask.set_index(i);
        }
        if let Some(id) = self.id_filter() {
            let mut a = AttrSet { mask, ..AttrSet::default() };
            a.mask.set_index(ATTR_INDEX_FULLPATH);
            let rc = lamplighter_listmgr::get::get_rm_entry(&mut self.lmgr, self.env.schema, &id, &mut a,
                                                             self.env.numbers);
            if rc == DB_SUCCESS {
                self.undelete_one(out, &id, &a);
            } else if rc == DB_NOT_EXISTS {
                logs::display(self.env.log, LVL_CRIT, LOGTAG,
                    format!("{}: fid not found in removed entries", id.to_str()).as_bytes());
            } else {
                logs::display(self.env.log, LVL_CRIT, LOGTAG,
                    format!("ERROR {rc} in ListMgr_GetRmEntry({})", id.to_str()).as_bytes());
            }
            return rc;
        }
        let mut f = self.path_filter();
        let numbers = self.env.numbers;
        let mut rm = match RmList::new(&mut self.lmgr, self.env.schema, f.as_mut(), None, numbers) {
            Ok(r) => r,
            Err(_) => {
                logs::display(self.env.log, LVL_CRIT, LOGTAG, b"ERROR: Could not retrieve removed entries from database.");
                return -1;
            }
        };
        // (the list is read first: each recovery writes the database)
        let mut all = Vec::new();
        while let Ok(Some(x)) = rm.next(&self.lmgr, self.env.schema, numbers) {
            all.push(x);
        }
        drop(rm);
        for (id, a) in all {
            self.undelete_one(out, &id, &a);
        }
        out.write(b"\nundelete summary:\n");
        for (st, name) in ST_NAMES.iter().enumerate() {
            out.write(format!("\t{:9} {name}\n", self.counters[st]).as_bytes());
        }
        out.write(format!("\t{:9} DB errors\n", self.db_err).as_bytes());
        0
    }
}

fn main() {
    let args: Vec<Vec<u8>> = std::env::args_os().map(|a| { use std::os::unix::ffi::OsStrExt; a.as_bytes().to_vec() })
        .collect();
    let bin = String::from_utf8_lossy(args[0].rsplit(|&c| c == b'/').next().unwrap_or(&args[0])).into_owned();
    let mut opt = undel::Getopt::new(&args, "LRs:f:l:hV", &[("list", 0, b'L'), ("restore", 0, b'R'),
        ("statusmgr", 1, b's'), ("status-mgr", 1, b's'), ("config-file", 1, b'f'), ("log-level", 1, b'l'),
        ("help", 0, b'h'), ("version", 0, b'V')]);
    let help = || print!("{}", HELP.replacen("%s", &bin, 1));
    let (mut action, mut sm_name, mut config, mut forced) = (Action::None, Vec::new(), Vec::new(), None);
    while let Some((c, arg)) = opt.next() {
        match c {
            b'L' => {
                if action != Action::None && action != Action::List {
                    eprint(b"WARNING: only a single action (--list or --restore) is expected\non command line. '--restore' will be ignored.\n");
                }
                action = Action::List;
            }
            b'R' => {
                if action != Action::None && action != Action::Restore {
                    eprint(b"WARNING: only a single action (--list or --restore) is expected\non command line. '--list' will be ignored.\n");
                }
                action = Action::Restore;
            }
            b's' => {
                if !sm_name.is_empty() {
                    eprint(&cat!(b"WARNING: only a single status manager is expected on command line. '", arg,
                        b"' ignored.\n"));
                } else {
                    sm_name = arg;
                    sm_name.truncate(SM_NAME_MAX);
                }
            }
            b'f' => {
                config = arg;
                config.truncate(1023);
            }
            b'l' => forced = Some(undel::log_level(&arg)),
            b'h' => {
                help();
                std::process::exit(0);
            }
            b'V' => {
                print!("{}", lamplighter_common::build::version_banner(Some("rm cancellation tool")));
                std::process::exit(0);
            }
            _ => {
                help();
                std::process::exit(1);
            }
        }
    }
    let operands = opt.operands();
    if operands.len() > 1 {
        eprint(b"Error: too many arguments on command line: expected <path|fid>\n");
        std::process::exit(1);
    }
    let mut path_filter = operands.into_iter().next().unwrap_or_default();
    path_filter.truncate(4095);
    let s = undel::start(&bin, &config, forced, false, None);
    let log = s.log.clone();
    let smi = match undel::load_smi(&s, &sm_name) {
        Ok(i) => i,
        Err(rc) => std::process::exit(rc),
    };
    let loaded = s.loaded;
    let g = loaded.global.as_ref().expect("General");
    let lmgr_cfg = loaded.lmgr.as_ref().expect("ListManager");
    let schema = Box::leak(Box::new(Schema::new(&loaded.registry, g.uid_gid_as_numbers, g.lustre_projid)));
    schema.fs_path = g.fs_path.clone();
    schema.root_id = s.fs.root_id;
    let rc = lamplighter_listmgr::init::init(lmgr_cfg, schema, &log, 0);
    if rc != 0 {
        logs::display(&log, LVL_CRIT, LOGTAG, format!("Error initializing list manager: {} ({rc})", lmgr_err2str(rc))
            .as_bytes());
        std::process::exit(rc);
    }
    logs::display(&log, LVL_DEBUG, LOGTAG, b"ListManager successfully initialized");
    if check_last_fs(lmgr_cfg, g, &s.fs, &log) != 0 {
        std::process::exit(1);
    }
    let lmgr = match Lmgr::init_access(lmgr_cfg, &log) {
        Ok(l) => l,
        Err(rc) => {
            logs::display(&log, LVL_CRIT, LOGTAG, format!("Error {rc}: cannot connect to database").as_bytes());
            std::process::exit(rc);
        }
    };
    if !loaded.policies.as_ref().is_some_and(|p| p.manage_deleted) {
        logs::display(&log, LVL_CRIT, LOGTAG, b"Unsupported action: no defined policy manages deleted files");
        std::process::exit(libc::ENOTSUP);
    }
    let fs_path = lamplighter_config::cstr(&g.fs_path).to_vec();
    let fsname = s.fs.fsname.clone();
    let env = UndelEnv { log: &log, schema, sm_cfgs: loaded.smi.as_deref().unwrap_or(&[]), fs: &s.fs, fs_path: &fs_path,
        fsname: &fsname, cfg_path: &s.config, numbers: g.uid_gid_as_numbers,
        only_atime: lamplighter_config::reload::setting::last_access_only_atime(g.last_access_only_atime) };
    let mut tool = Tool { env, lmgr, smi, path_filter, counters: [0; RS_COUNT], db_err: 0 };
    let _ = tool.schema();
    let mut out = Out::new();
    let rc = match action {
        Action::List => tool.list_rm(&mut out),
        Action::Restore => tool.undelete(&mut out),
        Action::None => {
            help();
            1
        }
    };
    out.flush();
    std::process::exit(rc);
}
