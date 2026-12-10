// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood v3 (CEA): src/policies/policy_run.c
// (policy_action's actions), src/modules/mod_internal.c (action_helper,
// run_command, cb_collect_stdout), src/modules/common_actions.c
// (common_log), src/modules/alerter.c, src/modules/checker.c,
// src/modules/basic.c, src/modules/modeguard.c (enforce_mode) and
// src/common/rbh_misc.c (print_attrs, create_parent_of, mkdir_recurse),
// common_actions.c's copies and mod_internal.c's builtin_copy (stage 6e),
// common_actions.c's unlink, rmdir and move, lhsm.c's release and remove
// and backup.c's remove_executor (stage 6f).

//! The actions of a policy run (stages 6d to 6f, doc/RUST-POLICY-RUNS.md):
//! `common.log`, external commands, the status managers that wrap or
//! follow an action (`checker`, `alerter`, `basic`, `backup`, `lhsm`),
//! `modeguard.enforce_mode` (a chmod), the copies, the HSM requests, and
//! the actions that delete (`common.unlink`, `common.rmdir`,
//! `common.move`). Those act on the entry the run checked, not on a name:
//! its directory is opened, the entry's identity checked there, and it is
//! removed or moved relative to that directory; a path that names another
//! entry now is left alone (the run skips the entry and tags it invalid).

use crate::policy::PolicyInfo;
use crate::run::{Ectx, ParamTable, PostAction};
use lamplighter_config::attrs::*;
use lamplighter_config::cat;
use lamplighter_config::cvt::{format_duration_float, format_file_size};
use lamplighter_config::logs::{self, LVL_CRIT, LVL_DEBUG, LVL_EVENT, LVL_FULL, LVL_MAJOR};
use lamplighter_config::policies::Action;
use lamplighter_config::smcfg::SmConfig;
use lamplighter_listmgr::attrset::AttrSet;
use lamplighter_listmgr::fsinfo::EntryId;

/// Whether an action function is translated (a policy naming another one
/// is refused before its run starts)
pub fn action_translated(name: &[u8]) -> bool {
    const ALL: &[&[u8]] = &[b"common.log", b"alerter.alert", b"modeguard.enforce_mode", b"common.copy",
                            b"common.sendfile", b"common.gzip", b"common.unlink", b"common.rmdir", b"common.move"];
    const LHSM: &[&[u8]] = &[b"lhsm.archive", b"lhsm.release", b"lhsm.hsm_remove", b"lhsm.remove"];
    ALL.contains(&name) || (cfg!(feature = "lhsm") && LHSM.contains(&name))
}

/// Whether a status manager's part in an action is translated: in Lustre
/// builds, backup (with FIDs, as the C module: its archive and the
/// removal of deleted entries' copies; its release is shook's, not
/// ported) and lhsm (archive, release, removal)
pub fn sm_translated(name: &str, implements: &[u8]) -> bool {
    let i = implements.to_ascii_lowercase();
    match name {
        "basic" | "checker" | "alerter" | "modeguard" => true,
        "backup" => cfg!(all(feature = "lustre", feature = "fid"))
            && [b"archive".as_slice(), b"removed", b"deleted"].contains(&i.as_slice()),
        "lhsm" => cfg!(feature = "lhsm")
            && [b"archive".as_slice(), b"release", b"removed", b"deleted"].contains(&i.as_slice()),
        _ => false,
    }
}

/// modeguard's DEFAULT_SET_MASK, DEFAULT_CLEAR_MASK
const MODEGUARD_DEFAULT: (u32, u32) = (0o2000, 0);

/// the (status, info) attributes of the status managers, by index
const ALERTER_LAST_CHECK: u32 = 0;
const ALERTER_LAST_ALERT: u32 = 1;
const CHECK_LAST_CHECK: u32 = 0;
const CHECK_LAST_SUCCESS: u32 = 1;
const CHECK_OUTPUT: u32 = 2;

fn now() -> u32 {
    // SAFETY: time(NULL)
    unsafe { libc::time(std::ptr::null_mut()) as u32 }
}

impl PolicyInfo {
    /// policy_action after its dry-run return: the status manager's
    /// executor when it has one, else the action and the status manager's
    /// action callback
    pub(crate) fn run_action(&self, e: &mut Ectx, action: &Action) -> i32 {
        let smi = self.descr.status_mgr;
        let sm_name = smi.map(|i| self.env.schema.reg.instances[i as usize].sm.name);
        match sm_name {
            Some("checker") => return self.check_executor(smi.unwrap(), action, e),
            Some("alerter") => return self.alerter_executor(smi.unwrap(), action, e),
            #[cfg(all(feature = "lustre", feature = "fid"))]
            Some("backup") => return self.backup_executor(smi.unwrap(), action, e),
            _ => {}
        }
        let id = e.item.id.clone();
        let rc = match action {
            Action::Function(name) => {
                self.display(LVL_DEBUG, &cat!(format!("{}: action: ", id.to_str()).as_bytes(), name));
                self.call_function(name, &id, &mut e.fresh, &e.params, &mut e.after_action, true)
            }
            Action::Command(cmd) => {
                let rule = e.rule.map(|r| &self.descr.rules[r]);
                let fileset = e.fileset.map(|f| &self.env.pols.filesets[f]);
                let mut addl: Vec<(&[u8], Option<&[u8]>)> = Vec::new();
                if let Some(r) = rule {
                    addl.push((b"rule", Some(&r.id)));
                }
                if let Some(fs) = fileset {
                    addl.push((b"fileclass", Some(&fs.id)));
                }
                let descr = format!("action command '{}'", String::from_utf8_lossy(&cmd[0]));
                let fsname = self.env.fs.lock().unwrap_or_else(|x| x.into_inner()).fsname.clone();
                let user = |name: &[u8]| e.params.get(name);
                let ctx = self.subst_ctx(Some(&id), Some(&e.fresh), &addl, &fsname, Some(&user));
                match lamplighter_tools::exec::subst_shell_params(&ctx, cmd, &descr) {
                    Err(rc) => rc,
                    Ok(c) => {
                        if self.env.log.debug_level() >= LVL_DEBUG {
                            self.display(LVL_DEBUG, &cat!(format!("{}: action: cmd(", id.to_str()).as_bytes(),
                                c.join(&b' '), b")"));
                        }
                        let log = self.env.log.clone();
                        lamplighter_tools::exec::execute_shell_command_cb(&self.env.log, &c,
                            &mut |stream, line| lamplighter_tools::exec::cb_stderr_to_log(&log, LVL_DEBUG, stream, line))
                    }
                }
            }
            Action::Unset | Action::None => 0,
        };
        // the action callback (basic_sm_action_cb: it never fails)
        if let (Some(i), Some("basic")) = (smi, sm_name) {
            let smi = &self.env.schema.reg.instances[i as usize];
            crate::status::set_status_attr(smi, &mut e.fresh, if rc == 0 { "ok" } else { "failed" });
        }
        #[cfg(feature = "lhsm")]
        if let (Some(i), Some("lhsm")) = (smi, sm_name) {
            return self.lhsm_action_cb(i, rc, e);
        }
        rc
    }

    /// an action function, by name (refused before the run for the
    /// others). `own`: the entry's `fullpath` is its own path (not a
    /// backend's copy, for the backup status manager)
    fn call_function(&self, name: &[u8], id: &EntryId, a: &mut AttrSet, params: &ParamTable,
                     after: &mut PostAction, own: bool) -> i32 {
        match name {
            b"common.log" => self.common_log(id, a, params, after),
            b"alerter.alert" => self.alerter_alert(id, a, params),
            b"modeguard.enforce_mode" => self.modeguard_enforce_mode(id, a, after),
            #[cfg(feature = "lhsm")]
            b"lhsm.archive" => self.lhsm_action(HUA_ARCHIVE, id, a, params),
            #[cfg(feature = "lhsm")]
            b"lhsm.release" => self.lhsm_action(HUA_RELEASE, id, a, params),
            #[cfg(feature = "lhsm")]
            b"lhsm.hsm_remove" | b"lhsm.remove" => self.lhsm_action(HUA_REMOVE, id, a, params),
            b"common.unlink" => self.common_unlink(id, a, params, after, own),
            b"common.rmdir" => self.common_rmdir(id, a, after, own),
            b"common.move" => self.common_move(id, a, params, after, own),
            b"common.copy" => self.common_copy(a, params, after, 0),
            b"common.sendfile" => self.common_copy(a, params, after, CP_USE_SENDFILE),
            b"common.gzip" => self.common_copy(a, params, after, CP_COMPRESS),
            _ => unreachable!("action '{}' is refused before a run", String::from_utf8_lossy(name)),
        }
    }

    /// action_helper (mod_internal.c), for the status managers' executors;
    /// `out`: where a command's first output line goes; `own`: the entry's
    /// `fullpath` is its own (as call_function)
    fn action_helper(&self, action: &Action, name: &str, e: &mut Ectx, out: Option<&mut Vec<u8>>, own: bool) -> i32 {
        let id = e.item.id.clone();
        let log = &self.env.log;
        match action {
            Action::Command(cmd) => {
                // run_command
                let fsname = self.env.fs.lock().unwrap_or_else(|x| x.into_inner()).fsname.clone();
                let user = |k: &[u8]| e.params.get(k);
                let ctx = self.subst_ctx(Some(&id), Some(&e.fresh), &[], &fsname, Some(&user));
                let c = match lamplighter_tools::exec::subst_shell_params(&ctx, cmd, "command") {
                    Ok(c) => c,
                    Err(rc) => return rc,
                };
                if log.debug_level() >= LVL_DEBUG {
                    logs::display(log, LVL_DEBUG, "run_command", &cat!(format!("{}: {name} action: cmd(",
                        id.to_str()).as_bytes(), c.join(&b' '), b")"));
                }
                match out {
                    None => {
                        let l2 = log.clone();
                        lamplighter_tools::exec::execute_shell_command_cb(log, &c,
                            &mut |stream, line| lamplighter_tools::exec::cb_stderr_to_log(&l2, LVL_DEBUG, stream, line))
                    }
                    Some(out) => {
                        let l2 = log.clone();
                        // cb_collect_stdout: the first line of the output
                        // (each line without its newline); error lines in
                        // the log
                        lamplighter_tools::exec::execute_shell_command_cb(log, &c, &mut |stream, line| {
                            let line = line.strip_suffix(b"\n").unwrap_or(line);
                            if stream == libc::STDOUT_FILENO {
                                if out.is_empty() {
                                    out.extend_from_slice(line);
                                }
                            } else if stream == libc::STDERR_FILENO {
                                logs::display(&l2, LVL_EVENT, "cmd_stderr", line);
                            }
                        })
                    }
                }
            }
            Action::Function(f) => {
                logs::display(log, LVL_DEBUG, "action_helper",
                    &cat!(format!("{}: {name} action: ", id.to_str()).as_bytes(), f));
                self.call_function(f, &id, &mut e.fresh, &e.params, &mut e.after_action, own)
            }
            Action::None => {
                logs::display(log, LVL_DEBUG, "action_helper", format!("{name}({}): noop", id.to_str()).as_bytes());
                0
            }
            Action::Unset => {
                logs::display(log, LVL_EVENT, "action_helper",
                    format!("{name}({}): no action specified", id.to_str()).as_bytes());
                0
            }
        }
    }

    /// check_executor (checker.c)
    fn check_executor(&self, si: u32, action: &Action, e: &mut Ectx) -> i32 {
        let smi = &self.env.schema.reg.instances[si as usize];
        e.after_action = PostAction::Update;
        let mut out = Vec::new();
        let rc = self.action_helper(action, "check", e, Some(&mut out), true);
        let t = now();
        crate::status::set_uint_info(smi, &mut e.fresh, CHECK_LAST_CHECK, t);
        if rc == 0 {
            crate::status::set_status_attr(smi, &mut e.fresh, "ok");
            crate::status::set_uint_info(smi, &mut e.fresh, CHECK_LAST_SUCCESS, t);
            if matches!(action, Action::Command(_)) {
                logs::display(&self.env.log, LVL_DEBUG, "check_exec",
                    &cat!(b"check command output='", out.as_slice(), b"'"));
                crate::status::set_info(smi, &mut e.fresh, CHECK_OUTPUT, out);
            }
        } else {
            crate::status::set_status_attr(smi, &mut e.fresh, "failed");
            logs::display(&self.env.log, LVL_EVENT, "check_exec", &cat!(
                format!("check command FAILED on: {} (", e.item.id.nobrace()).as_bytes(),
                e.fresh.fullpath.as_slice(), b")"));
        }
        rc
    }

    /// alerter_executor (alerter.c)
    fn alerter_executor(&self, si: u32, action: &Action, e: &mut Ectx) -> i32 {
        const TAG: &str = "alerter";
        let smi = &self.env.schema.reg.instances[si as usize];
        let Some(val) = e.params.get(b"alert") else {
            logs::display(&self.env.log, LVL_MAJOR, TAG,
                b"Missing action parameter 'alert = yes/clear' for 'alerter' status manager");
            return -libc::EINVAL;
        };
        let (status, alert) = if val.eq_ignore_ascii_case(b"clear") {
            ("clear", false)
        } else if val.eq_ignore_ascii_case(b"raise") {
            ("alert", true)
        } else {
            logs::display(&self.env.log, LVL_MAJOR, TAG,
                b"Invalid value for 'alert' action parameter: 'raise' or 'clear' expected");
            return -libc::EINVAL;
        };
        e.after_action = PostAction::Update;
        let rc = self.action_helper(action, "alert", e, None, true);
        if rc != 0 {
            return rc;
        }
        crate::status::set_uint_info(smi, &mut e.fresh, ALERTER_LAST_CHECK, now());
        if alert {
            crate::status::set_uint_info(smi, &mut e.fresh, ALERTER_LAST_ALERT, now());
        }
        crate::status::set_status_attr(smi, &mut e.fresh, status)
    }

    /// common_log (common_actions.c)
    fn common_log(&self, id: &EntryId, a: &AttrSet, params: &ParamTable, after: &mut PostAction) -> i32 {
        let path: &[u8] = if a.has(ATTR_INDEX_FULLPATH) { &a.fullpath } else { b"" };
        logs::display(&self.env.log, LVL_MAJOR, "LogAction", &cat!(format!("fid={}, path=", id.to_str()).as_bytes(),
            lamplighter_config::cstr(path), b", params={", params.serialize_ext(true), b"}"));
        *after = PostAction::Update;
        0
    }

    /// alerter_alert (alerter.c): the entry in an alert (batched during a
    /// run), never mailed
    fn alerter_alert(&self, id: &EntryId, a: &AttrSet, params: &ParamTable) -> i32 {
        let str_id = if a.has(ATTR_INDEX_FULLPATH) { a.fullpath.clone() } else { id.to_str().into_bytes() };
        let info = self.print_attrs(a);
        let title = params.get(b"title").unwrap_or_default();
        logs::entry_alert(&self.env.log, &self.env.g.fs_path, &title, b"entry matches alert rule",
            lamplighter_config::cstr(&str_id), &info);
        0
    }

    /// modeguard_enforce_mode (modeguard.c): the mode's set and cleared
    /// bits put right (chmod); the database is left as it was (PA_NONE, as
    /// C: the entry's next scan or update records it)
    fn modeguard_enforce_mode(&self, id: &EntryId, a: &AttrSet, after: &mut PostAction) -> i32 {
        const TAG: &str = "modeguard";
        *after = PostAction::None;
        if !a.has(ATTR_INDEX_MODE) {
            logs::display(&self.env.log, LVL_MAJOR, TAG,
                format!("{}: missing 'mode' attr for checking entry status", id.to_str()).as_bytes());
            return -libc::EINVAL;
        }
        if !a.has(ATTR_INDEX_FULLPATH) {
            logs::display(&self.env.log, LVL_MAJOR, TAG,
                format!("{}: missing 'fullpath' attr for checking entry status", id.to_str()).as_bytes());
            return -libc::EINVAL;
        }
        let (set, clear) = self.env.sm_cfgs.iter().find_map(|c| match c {
            SmConfig::Modeguard { set_mask, clear_mask } => Some((*set_mask, *clear_mask)),
            _ => None,
        }).unwrap_or(MODEGUARD_DEFAULT);
        let mode = a.mode;
        let path = lamplighter_config::cstr(&a.fullpath);
        let fixed = (mode | set) & !clear;
        if mode != fixed {
            logs::display(&self.env.log, LVL_EVENT, TAG, &cat!(format!("Fixing invalid mode {mode:04o} to {fixed:04o} \
                for '").as_bytes(), path, b"'"));
            let cpath = std::ffi::CString::new(path).expect("no NUL");
            // SAFETY: chmod(2) on a NUL-terminated path
            if unsafe { libc::chmod(cpath.as_ptr(), fixed as libc::mode_t) } != 0 {
                let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if errno != libc::ENOENT {
                    logs::display(&self.env.log, LVL_MAJOR, TAG, &cat!(format!("chmod {fixed:04o} failed on '")
                        .as_bytes(), path, format!("' with error {}", crate::strerror(errno)).as_bytes()));
                    return -errno;
                }
            }
        }
        0
    }

    /// print_attrs(brief=false) with no mask (rbh_misc.c): the entry's
    /// attributes, one per line, for an alert. (C's loop over the status
    /// managers reused its index for their attributes, skipping the
    /// instances after one whose attributes were printed: each one is
    /// printed here, as in print_attrs_brief.)
    fn print_attrs(&self, a: &AttrSet) -> Vec<u8> {
        let has = |i: u32| a.has(i);
        let cstr = lamplighter_config::cstr;
        let mut o: Vec<u8> = Vec::new();
        let ago = |t: u64| format_duration_float(now() as i64 - t as u32 as i64);
        if has(ATTR_INDEX_FULLPATH) {
            o.extend_from_slice(&cat!(b"Path:     \"", cstr(&a.fullpath), b"\"\n"));
        } else if has(ATTR_INDEX_NAME) {
            o.extend_from_slice(&cat!(b"Name:     \"", cstr(&a.name), b"\"\n"));
        }
        if has(ATTR_INDEX_PARENT_ID) {
            o.extend_from_slice(format!("Parent:   {}\n", a.parent_id.to_str()).as_bytes());
        }
        if has(ATTR_INDEX_TYPE) {
            o.extend_from_slice(&cat!(b"Type:     ", cstr(&a.type_), b"\n"));
        }
        if has(ATTR_INDEX_NLINK) {
            o.extend_from_slice(format!("Nlinks:   {}\n", a.nlink as u32).as_bytes());
        }
        if has(ATTR_INDEX_MODE) {
            let mode = if a.mode == 0 { "0".to_string() } else { format!("0{:o}", a.mode) };
            o.extend_from_slice(format!("Mode:     {mode}\n").as_bytes());
        }
        let numbers = self.env.g.uid_gid_as_numbers;
        for (i, key, own) in [(ATTR_INDEX_UID, "Owner", &a.uid), (ATTR_INDEX_GID, "Group", &a.gid)] {
            if has(i) {
                if numbers {
                    o.extend_from_slice(format!("{key}:    \"{}\"\n", own.num).as_bytes());
                } else {
                    o.extend_from_slice(&cat!(format!("{key}:    \"").as_bytes(), cstr(&own.txt), b"\"\n"));
                }
            }
        }
        if has(ATTR_INDEX_SIZE) {
            o.extend_from_slice(&cat!(b"Size:     ", format_file_size(a.size), b"\n"));
        }
        if has(ATTR_INDEX_BLOCKS) {
            o.extend_from_slice(format!("Blocks:   {}\n", a.blocks).as_bytes());
        }
        if has(ATTR_INDEX_DEPTH) {
            o.extend_from_slice(format!("Depth:    {}\n", a.depth).as_bytes());
        }
        if has(ATTR_INDEX_DIRCOUNT) {
            o.extend_from_slice(format!("DirCount: {}\n", a.dircount).as_bytes());
        }
        for (i, label, t) in [(ATTR_INDEX_LAST_ACCESS, "Last Access", a.last_access),
                              (ATTR_INDEX_LAST_MOD, "Last Mod", a.last_mod),
                              (ATTR_INDEX_LAST_MDCHANGE, "Last Change", a.last_mdchange),
                              (ATTR_INDEX_CREATION_TIME, "Creation", a.creation_time)] {
            if has(i) {
                o.extend_from_slice(&cat!(format!("{label}: ").as_bytes(), ago(t), b" ago\n"));
            }
        }
        if cfg!(feature = "lustre") {
            if has(ATTR_INDEX_STRIPE_ITEMS) {
                let list = if a.stripe_items.is_empty() {
                    b"(none)".to_vec()
                } else {
                    a.stripe_items.iter().map(|x| format!("ost#{}: {}", x.ost_idx, x.obj_id as u32))
                        .collect::<Vec<_>>().join(", ").into_bytes()
                };
                o.extend_from_slice(&cat!(b"Stripes: ", list, b"\n"));
            }
            if has(ATTR_INDEX_STRIPE_INFO) {
                o.extend_from_slice(&cat!(format!("Stripe count: {}\nStripe size:  ", a.stripe_info.stripe_count)
                    .as_bytes(), format_file_size(a.stripe_info.stripe_size as u64), b"\n"));
                if !cstr(&a.stripe_info.pool_name).is_empty() {
                    o.extend_from_slice(&cat!(b"OST pool:     ", cstr(&a.stripe_info.pool_name), b"\n"));
                }
            }
        }
        for (i, smi) in self.env.schema.reg.instances.iter().enumerate() {
            if a.mask.status & (1 << i) != 0 {
                let v = a.status.get(i).cloned().flatten().unwrap_or_default();
                o.extend_from_slice(&cat!(smi.user_name.as_slice(), b":  ", cstr(&v), b"\n"));
            }
            for (k, def) in smi.sm.info.iter().enumerate() {
                let idx = smi.sm_info_offset + k as u32;
                if a.mask.sm_info & (1u64 << idx) == 0 {
                    continue;
                }
                let raw = a.sm_info.get(idx as usize).cloned().flatten().unwrap_or_default();
                let v = cstr(&raw);
                let shown: Vec<u8> = match def.db_type {
                    lamplighter_config::smi::DbType::Text => [b"\"", v, b"\""].concat(),
                    lamplighter_config::smi::DbType::Bool => {
                        let t = String::from_utf8_lossy(v).trim().parse::<i64>().unwrap_or(0);
                        if t != 0 { b"1".to_vec() } else { b"0".to_vec() }
                    }
                    _ => v.to_vec(),
                };
                o.extend_from_slice(&cat!(self.env.schema.reg.attrs[idx as usize].user_attr_name.as_slice(), b":  ", shown,
                    b"\n"));
            }
        }
        if has(ATTR_INDEX_LINK) {
            o.extend_from_slice(&cat!(b"link: \"", cstr(&a.link), b"\"\n"));
        }
        o
    }
}

// --- the built-in copies (stage 6e) --------------------------------------------

const CP_TAG: &str = "cp";
const MKDIR_TAG: &str = "MkDir";
/// copy_flags_e
pub(crate) const CP_COMPRESS: u32 = 1 << 0;
pub(crate) const CP_USE_SENDFILE: u32 = 1 << 1;
const CP_NO_SYNC: u32 = 1 << 2;
const CP_COPYBACK: u32 = 1 << 3;
const CP_MKDIR: u32 = 1 << 4;
const Z_OK: libc::c_int = 0;

// zlib, as the C modules use it (the same gzip stream, byte for byte)
#[link(name = "z")]
extern "C" {
    fn gzdopen(fd: libc::c_int, mode: *const libc::c_char) -> *mut libc::c_void;
    fn gzread(gz: *mut libc::c_void, buf: *mut libc::c_void, len: libc::c_uint) -> libc::c_int;
    fn gzwrite(gz: *mut libc::c_void, buf: *const libc::c_void, len: libc::c_uint) -> libc::c_int;
    fn gzclose(gz: *mut libc::c_void) -> libc::c_int;
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn cpath(p: &[u8]) -> std::ffi::CString {
    std::ffi::CString::new(lamplighter_config::cstr(p)).expect("no NUL")
}

/// "%#x"
fn alt_hex(v: u32) -> String {
    if v == 0 { "0".to_string() } else { format!("{v:#x}") }
}

/// cp_params2flags
fn cp_params2flags(params: &ParamTable) -> u32 {
    let mut flg = 0;
    for (name, f) in [("compress", CP_COMPRESS), ("nosync", CP_NO_SYNC), ("copyback", CP_COPYBACK),
                      ("mkdir", CP_MKDIR)] {
        if params.get(name.as_bytes()).is_some_and(|v| lamplighter_config::cvt::str2bool(&v) == 1) {
            flg |= f;
        }
    }
    flg
}

/// The built-in copies and the directories they make, with what they need
/// of a run (lamplighter-undelete runs them with no policy)
pub(crate) struct Copier<'a> {
    pub log: &'a lamplighter_config::logs::LogState,
    pub fs_path: &'a [u8],
}

impl PolicyInfo {
    pub(crate) fn copier(&self) -> Copier<'_> {
        Copier { log: &self.env.log, fs_path: lamplighter_config::cstr(&self.env.g.fs_path) }
    }

    pub(crate) fn cp_log(&self, level: i32, msg: &[u8]) {
        self.copier().cp_log(level, msg)
    }

    fn common_copy(&self, a: &AttrSet, params: &ParamTable, after: &mut PostAction, extra: u32) -> i32 {
        self.copier().common_copy(a, params, after, extra)
    }

    pub(crate) fn create_parent_of(&self, child: &[u8]) -> i32 {
        self.copier().create_parent_of(child)
    }
}

impl Copier<'_> {
    fn cp_log(&self, level: i32, msg: &[u8]) {
        logs::display(self.log, level, CP_TAG, msg);
    }

    /// common_copy, common_sendfile, common_gzip (`extra`: CP_USE_SENDFILE,
    /// CP_COMPRESS)
    pub(crate) fn common_copy(&self, a: &AttrSet, params: &ParamTable, after: &mut PostAction, extra: u32) -> i32 {
        let flags = cp_params2flags(params);
        let target = params.get(b"targetpath");
        let oflg = if flags & CP_COPYBACK != 0 { libc::O_WRONLY } else { libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC };
        let (Some(target), true) = (target, a.has(ATTR_INDEX_FULLPATH)) else {
            self.cp_log(LVL_MAJOR, if extra == CP_COMPRESS {
                b"Missing mandatory attribute to perform file copy (fullpath or targetpath)".as_slice()
            } else {
                b"Missing mandatory attribute to perform file copy (fullpath or backendpath)"
            });
            return -libc::EINVAL;
        };
        let rc = self.builtin_copy(lamplighter_config::cstr(&a.fullpath), lamplighter_config::cstr(&target), oflg,
            flags & CP_COPYBACK == 0, flags | extra);
        *after = PostAction::Update;
        rc
    }

    /// builtin_copy: 0 or a negative errno
    fn builtin_copy(&self, src: &[u8], dst: &[u8], oflags: i32, save_attrs: bool, flags: u32) -> i32 {
        logs::display(self.log, LVL_DEBUG, "Mod", &cat!(b"builtin_copy('", src, b"', '", dst,
            format!("', oflg={}, save_attrs={}, flags={})", alt_hex(oflags as u32), save_attrs as i32,
                alt_hex(flags)).as_bytes()));
        let (csrc, cdst) = (cpath(src), cpath(dst));
        // SAFETY: open(2) on a NUL-terminated path
        let src_fd = unsafe { libc::open(csrc.as_ptr(), libc::O_RDONLY | libc::O_NOATIME) };
        if src_fd < 0 {
            let e = errno();
            self.cp_log(LVL_MAJOR, &cat!(b"Can't open ", src, format!(" for read: {}", crate::strerror(e)).as_bytes()));
            return -e;
        }
        // SAFETY: a zeroed stat filled by fstat(2) on an open descriptor
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let mut rc = 0;
        if unsafe { libc::fstat(src_fd, &mut st) } != 0 {
            rc = -errno();
            self.cp_log(LVL_MAJOR, &cat!(b"Failed to stat ", src, format!(": {}", crate::strerror(-rc)).as_bytes()));
        }
        if rc == 0 && flags & CP_MKDIR != 0 {
            let r = self.create_parent_of(dst);
            if r != 0 && r != -libc::EEXIST {
                rc = r;
            }
        }
        if rc == 0 {
            // SAFETY: open(2) on a NUL-terminated path
            let dst_fd = unsafe { libc::open(cdst.as_ptr(), oflags, (st.st_mode & 0o7777) as libc::c_uint) };
            if dst_fd < 0 {
                rc = -errno();
                self.cp_log(LVL_MAJOR, &cat!(b"Can't open ", dst,
                    format!(" for write: {}", crate::strerror(-rc)).as_bytes()));
            } else {
                rc = if flags & CP_COMPRESS == 0 && flags & CP_USE_SENDFILE != 0 {
                    self.copy_sendfile(src, dst, src_fd, dst_fd, &st, flags)
                } else {
                    self.copy_standard(src, dst, src_fd, dst_fd, &st, flags)
                };
                // SAFETY: closing the descriptor opened above
                if unsafe { libc::close(dst_fd) } != 0 && rc == 0 {
                    let e = errno();
                    rc = if e != 0 { -e } else { -libc::EIO };
                    self.cp_log(LVL_MAJOR, &cat!(b"close failed on ", dst,
                        format!(": {}", crate::strerror(-rc)).as_bytes()));
                }
            }
        }
        // SAFETY: closing the descriptor opened above
        unsafe { libc::close(src_fd) };
        if rc == 0 && save_attrs {
            rc = file_clone_attrs(&cdst, &st);
        }
        rc
    }

    /// builtin_copy_standard, with zlib for gzip: the target compressed
    /// (an archive), or the source uncompressed (`copyback`). (C synced the
    /// target before closing the compression stream, whose last data were
    /// written after the sync; and it flushed the stream that reads a
    /// compressed source, which zlib refuses, so a compressed copy back
    /// always failed with "compression error". Fixed: the stream is closed,
    /// then the target synced.)
    fn copy_standard(&self, src: &[u8], dst: &[u8], src_fd: i32, dst_fd: i32, src_st: &libc::stat, flags: u32) -> i32 {
        let compressed_src = flags & CP_COMPRESS != 0 && flags & CP_COPYBACK != 0;
        let compress_dst = flags & CP_COMPRESS != 0 && flags & CP_COPYBACK == 0;
        let mut gz: *mut libc::c_void = std::ptr::null_mut();
        if compressed_src || compress_dst {
            // SAFETY: dup(2) of an open descriptor, which gzdopen then owns
            let fd = unsafe { libc::dup(if compressed_src { src_fd } else { dst_fd }) };
            gz = unsafe { gzdopen(fd, if compressed_src { c"rb".as_ptr() } else { c"wb".as_ptr() }) };
            if gz.is_null() {
                self.cp_log(LVL_MAJOR, b"Failed to initialize decompression stream");
                // SAFETY: the duplicate above, which gzdopen did not take
                unsafe { libc::close(fd) };
                return -libc::EIO;
            }
        }
        let mut rc = 0;
        // SAFETY: a zeroed stat filled by fstat(2) on an open descriptor
        let mut dst_st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(dst_fd, &mut dst_st) } != 0 {
            rc = -errno();
            self.cp_log(LVL_MAJOR, &cat!(b"Failed to stat ", dst, format!(": {}", crate::strerror(-rc)).as_bytes()));
        }
        if rc == 0 {
            let io_size = (src_st.st_blksize.max(dst_st.st_blksize)) as usize;
            self.cp_log(LVL_DEBUG, format!("using IO size = {io_size}").as_bytes());
            let mut buf = vec![0u8; io_size];
            loop {
                // SAFETY: reading into a buffer of io_size bytes
                let r = unsafe {
                    if compressed_src {
                        gzread(gz, buf.as_mut_ptr() as *mut libc::c_void, io_size as libc::c_uint) as isize
                    } else {
                        libc::read(src_fd, buf.as_mut_ptr() as *mut libc::c_void, io_size)
                    }
                };
                if r < 0 {
                    rc = -errno();
                    break;
                }
                if r == 0 {
                    break;
                }
                // SAFETY: writing the r bytes just read
                let w = unsafe {
                    if compress_dst {
                        gzwrite(gz, buf.as_ptr() as *const libc::c_void, r as libc::c_uint) as isize
                    } else {
                        libc::write(dst_fd, buf.as_ptr() as *const libc::c_void, r as usize)
                    }
                };
                if w < 0 {
                    rc = -errno();
                    self.cp_log(LVL_MAJOR, &cat!(b"Copy error (", src, b" -> ", dst,
                        format!("): {}", crate::strerror(-rc)).as_bytes()));
                    break;
                } else if w < r {
                    self.cp_log(LVL_MAJOR, &cat!(b"Short write on ", dst, b", aborting copy"));
                    rc = -libc::EAGAIN;
                    break;
                }
            }
        }
        if !gz.is_null() {
            // SAFETY: closing the stream opened above (and its descriptor)
            if unsafe { gzclose(gz) } != Z_OK && rc == 0 {
                let e = errno();
                rc = if e != 0 { -e } else { -libc::EIO };
                // (C named the source in both directions)
                self.cp_log(LVL_MAJOR, &cat!(b"close failed on ", if compress_dst { dst } else { src },
                    b": error closing compression stream"));
            }
        }
        if rc == 0 {
            rc = flush_data(src_fd, dst_fd, flags);
        }
        rc
    }

    /// builtin_copy_sendfile. (C took sendfile's count of bytes copied
    /// for an error, failing every copy of a non-empty file, made one call
    /// (at most 2 GiB are copied by one), and asked fallocate for 0 bytes,
    /// an error, for an empty file. Fixed.)
    fn copy_sendfile(&self, src: &[u8], dst: &[u8], src_fd: i32, dst_fd: i32, st: &libc::stat, flags: u32) -> i32 {
        let size = st.st_size as i64;
        // SAFETY: fallocate(2) on an open descriptor
        if size > 0 && unsafe { libc::fallocate(dst_fd, 0, 0, size) } != 0 {
            let e = errno();
            self.cp_log(LVL_MAJOR, &cat!(b"Failed to fallocate ", dst, format!(": {}", crate::strerror(e)).as_bytes()));
            return -e;
        }
        let mut done: i64 = 0;
        while done < size {
            // SAFETY: sendfile(2) between open descriptors, from the
            // current offset
            let n = unsafe { libc::sendfile(dst_fd, src_fd, std::ptr::null_mut(), (size - done) as usize) };
            if n < 0 {
                let e = errno();
                self.cp_log(LVL_MAJOR, &cat!(b"Failed to sendfile(", src, b"->", dst,
                    format!("): {}", crate::strerror(e)).as_bytes()));
                return -e;
            }
            if n == 0 {
                break;
            }
            done += n as i64;
        }
        flush_data(src_fd, dst_fd, flags)
    }

    /// create_parent_of: the directories above `child`, created as needed
    /// (under the filesystem's root only); 0, -EEXIST or an error
    pub(crate) fn create_parent_of(&self, child: &[u8]) -> i32 {
        let dir = match child.iter().rposition(|&c| c == b'/') {
            None => b".".to_vec(),
            Some(0) => b"/".to_vec(),
            Some(i) => child[..i].to_vec(),
        };
        self.mkdir_recurse(&dir, 0o750)
    }

    /// mkdir_recurse
    fn mkdir_recurse(&self, full: &[u8], mode: u32) -> i32 {
        let fs = self.fs_path;
        let mk = |level: i32, msg: &[u8]| logs::display(self.log, level, MKDIR_TAG, msg);
        if !full.starts_with(fs) {
            mk(LVL_MAJOR, &cat!(b"Error: '", full, b"' in not under filesystem root '", fs, b"'"));
            return -libc::EINVAL;
        }
        let rest = &full[fs.len()..];
        if rest.is_empty() {
            return -libc::EEXIST;
        }
        if rest[0] != b'/' {
            mk(LVL_MAJOR, &cat!(b"Error: '", full, b"' in not under filesystem root '", fs, b"'"));
            return -libc::EINVAL;
        }
        let mut pos = fs.len() + 1;
        while let Some(o) = full[pos..].iter().position(|&c| c == b'/') {
            let part = &full[..pos + o];
            let cp = cpath(part);
            // SAFETY: lstat(2) and mkdir(2) on a NUL-terminated path
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::lstat(cp.as_ptr(), &mut st) } != 0 && errno() == libc::ENOENT {
                mk(LVL_FULL, &cat!(b"mkdir(", part, b")"));
                if unsafe { libc::mkdir(cp.as_ptr(), mode as libc::mode_t) } != 0 && errno() != libc::EEXIST {
                    let e = errno();
                    mk(LVL_CRIT, &cat!(b"mkdir(", part, format!(") failed: {}", crate::strerror(e)).as_bytes()));
                    return -e;
                }
            }
            pos += o + 1;
        }
        mk(LVL_FULL, &cat!(b"mkdir(", full, b")"));
        let cp = cpath(full);
        // SAFETY: mkdir(2) on a NUL-terminated path
        if unsafe { libc::mkdir(cp.as_ptr(), mode as libc::mode_t) } != 0 {
            let e = errno();
            if e == libc::EEXIST {
                return -libc::EEXIST;
            }
            mk(LVL_CRIT, &cat!(b"mkdir(", full, format!(") failed: {}", crate::strerror(e)).as_bytes()));
            return -e;
        }
        0
    }
}

/// flush_data: the source dropped from the page cache, the target synced
/// (unless `nosync`) and dropped
fn flush_data(src_fd: i32, dst_fd: i32, flags: u32) -> i32 {
    // SAFETY: advice and sync calls on open descriptors
    unsafe {
        libc::posix_fadvise(src_fd, 0, 0, libc::POSIX_FADV_DONTNEED);
        if flags & CP_NO_SYNC == 0 && libc::fdatasync(dst_fd) < 0 {
            return -errno();
        }
        libc::posix_fadvise(dst_fd, 0, 0, libc::POSIX_FADV_DONTNEED);
    }
    0
}

/// file_clone_attrs: the source's owner, mode and times on the copy
fn file_clone_attrs(tgt: &std::ffi::CStr, st: &libc::stat) -> i32 {
    // SAFETY: metadata calls on a NUL-terminated path
    unsafe {
        if libc::lchown(tgt.as_ptr(), st.st_uid, st.st_gid) != 0 {
            return -errno();
        }
        if libc::chmod(tgt.as_ptr(), st.st_mode & 0o7777) != 0 {
            return -errno();
        }
        let tb = libc::utimbuf { actime: st.st_atime, modtime: st.st_mtime };
        if libc::utime(tgt.as_ptr(), &tb) != 0 {
            return -errno();
        }
    }
    0
}

// --- the backup status manager's archive (stage 6e) ----------------------------

#[cfg(all(feature = "lustre", feature = "fid"))]
impl PolicyInfo {
    /// backup_common_executor: the archive, or the removal of a deleted
    /// entry's copy (the release is shook's, not ported: refused by the
    /// configuration)
    fn backup_executor(&self, si: u32, action: &Action, e: &mut Ectx) -> i32 {
        let implements = self.descr.implements.clone().unwrap_or_default();
        match implements.as_slice() {
            b"archive" => self.backup_copy(si, action, e),
            b"removed" | b"deleted" => self.backup_remove(si, action, e),
            _ => {
                logs::display(&self.env.log, LVL_CRIT, "Backup", &cat!(
                    b"Operation not supported by status manager backup: '", implements.as_slice(), b"'"));
                -libc::ENOTSUP
            }
        }
    }

    /// remove_executor: the policy's action on the copy in the backend
    /// (its path in place of the entry's)
    fn backup_remove(&self, si: u32, action: &Action, e: &mut Ectx) -> i32 {
        let env = self.env;
        let smi = &env.schema.reg.instances[si as usize];
        let fs_path = lamplighter_config::cstr(&env.g.fs_path).to_vec();
        let id = e.item.id.clone();
        let bkpath = crate::status::backup::remove_path(&env.log, smi, &env.sm_cfgs[si as usize], &id, &fs_path,
                                                        &e.fresh);
        let saved = (e.fresh.has(ATTR_INDEX_FULLPATH), e.fresh.fullpath.clone());
        e.fresh.fullpath = bkpath;
        e.fresh.mask.set_index(ATTR_INDEX_FULLPATH);
        let rc = self.action_helper(action, "remove", e, None, false);
        e.fresh.fullpath = saved.1;
        if !saved.0 {
            e.fresh.mask.std &= !(1 << ATTR_INDEX_FULLPATH);
        }
        rc
    }

    /// copy_executor and wrap_file_copy: the entry copied to the backend
    /// through a temporary ".xfer" copy, by the policy's action (its
    /// target, `targetpath`; its source, the entry's FID path)
    fn backup_copy(&self, si: u32, action: &Action, e: &mut Ectx) -> i32 {
        use crate::status::backup;
        let env = self.env;
        let log = &env.log;
        let smi = &env.schema.reg.instances[si as usize];
        let cfg = &env.sm_cfgs[si as usize];
        let fs_path = lamplighter_config::cstr(&env.g.fs_path).to_vec();
        let fspath = env.fs.lock().unwrap_or_else(|x| x.into_inner()).fid_path(&e.item.id);
        let id = e.item.id.clone();
        let (bkpath, is_link, moved) =
            match backup::archive_precheck(log, smi, cfg, &id, &fspath, &fs_path, &mut e.fresh) {
                Ok(x) => x,
                Err(rc) => return rc,
            };
        let rc = backup::create_parent_in_backend(log, cfg, &fs_path, &bkpath);
        if rc != 0 {
            return rc;
        }
        e.after_action = PostAction::Update;
        if is_link {
            return backup::archive_symlink(log, smi, &mut e.fresh, &fspath, &bkpath);
        }
        // the action's parameters, with the target (and compress, unless
        // the parameters say otherwise, when the backend compresses)
        let mut p = ParamTable::new();
        for (k, v) in e.params.entries() {
            p.set(&k, &v);
        }
        if backup::compress(cfg) && p.get(b"compress").is_none() {
            p.set(b"compress", b"1");
        }
        p.set(b"targetpath", &cat!(bkpath.as_slice(), b".xfer"));
        // the source: the FID path, in place of the entry's path
        let saved = (e.fresh.has(ATTR_INDEX_FULLPATH), e.fresh.fullpath.clone());
        e.fresh.fullpath = fspath.clone();
        e.fresh.mask.set_index(ATTR_INDEX_FULLPATH);
        let orig = std::mem::replace(&mut e.params, p);
        let rc = self.action_helper(action, "copy", e, None, false);
        e.params = orig;
        e.fresh.fullpath = saved.1;
        if !saved.0 {
            e.fresh.mask.std &= !(1 << ATTR_INDEX_FULLPATH);
        }
        let only_atime = lamplighter_config::reload::setting::last_access_only_atime(env.g.last_access_only_atime);
        backup::archive_file_done(log, smi, &mut e.fresh, &fspath, &bkpath, moved, rc, self.numbers(), only_atime)
    }
}

// --- the lhsm status manager's archive (stage 6e) -----------------------------

// llapi_hsm_request (struct hsm_request, then one struct hsm_user_item, packed: its lu_fid
// and hsm_extent; then the data: struct hsm_user_request)
#[cfg(feature = "lhsm")]
#[link(name = "lustreapi")]
extern "C" {
    fn llapi_hsm_request(path: *const libc::c_char, request: *const libc::c_void) -> libc::c_int;
}

/// enum hsm_user_action
#[cfg(feature = "lhsm")]
const HUA_ARCHIVE: u32 = 10;
#[cfg(feature = "lhsm")]
const HUA_RELEASE: u32 = 12;
#[cfg(feature = "lhsm")]
const HUA_REMOVE: u32 = 13;

#[cfg(feature = "lhsm")]
impl PolicyInfo {
    /// lhsm_action: an HSM request for the entry (archive, release,
    /// remove), to the archive its parameters name (archive_id; for a
    /// removal, else the entry's archive in the database; else 0), the
    /// other parameters passed to the copytool ("k=v,k2=v2")
    fn lhsm_action(&self, action: u32, id: &EntryId, a: &AttrSet, params: &ParamTable) -> i32 {
        const TAG: &str = "lhsm";
        let log = &self.env.log;
        let name = match action {
            HUA_ARCHIVE => "ARCHIVE",
            HUA_RELEASE => "RELEASE",
            _ => "REMOVE",
        };
        let archive_id = match params.get(b"archive_id") {
            None if action == HUA_REMOVE => self.lhsm_archive_id(a).unwrap_or(0),
            None => 0,
            Some(v) => {
                let n = lamplighter_config::cvt::str2int(&v);
                // (C took -2, -ENOENT, for no archive_id, and gave other
                // negative numbers back as the action's error, unlogged)
                if n < 0 {
                    logs::display(log, LVL_MAJOR, TAG, &cat!(b"Invalid archive_id '", v.as_slice(),
                        b"': index expected"));
                    return -libc::EINVAL;
                }
                n as u32
            }
        };
        let args = params.serialize_excl(true, &[b"archive_id"]);
        logs::display(log, LVL_DEBUG, TAG, &cat!(format!("action {name}, fid={}, archive_id={archive_id}, \
            parameters='", id.to_str()).as_bytes(), args.as_slice(), b"'"));
        // the request: hsm_request (24 bytes), one hsm_user_item (32), the
        // data with its final NUL
        let data_len = if args.is_empty() { 0 } else { args.len() + 1 };
        let total = 24 + 32 + data_len;
        let mut buf = vec![0u64; total.div_ceil(8)];
        {
            // SAFETY: a byte view of the u64 buffer, `total` bytes long at least
            let b = unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, buf.len() * 8) };
            b[0..4].copy_from_slice(&action.to_ne_bytes());
            b[4..8].copy_from_slice(&archive_id.to_ne_bytes());
            // hr_flags: 0
            b[16..20].copy_from_slice(&1u32.to_ne_bytes());
            b[20..24].copy_from_slice(&(data_len as u32).to_ne_bytes());
            b[24..32].copy_from_slice(&id.seq.to_ne_bytes());
            b[32..36].copy_from_slice(&id.oid.to_ne_bytes());
            b[36..40].copy_from_slice(&id.ver.to_ne_bytes());
            // the whole file: offset 0, length -1
            b[48..56].copy_from_slice(&u64::MAX.to_ne_bytes());
            b[56..56 + args.len()].copy_from_slice(&args);
        }
        let root = lamplighter_config::cstr(&self.env.g.fs_path).to_vec();
        let croot = std::ffi::CString::new(root.clone()).unwrap_or_default();
        // SAFETY: a C string and a request built as liblustreapi's
        let rc = unsafe { llapi_hsm_request(croot.as_ptr(), buf.as_ptr() as *const libc::c_void) };
        if rc != 0 {
            logs::display(log, LVL_CRIT, TAG, &cat!(format!("ERROR performing HSM request({name}, root=").as_bytes(),
                root.as_slice(), format!(", fid={}): {}", id.to_str(), crate::strerror(-rc)).as_bytes()));
        }
        rc
    }

    /// the entry's archive in the database (sm_attr_get "lhsm.archive_id")
    fn lhsm_archive_id(&self, a: &AttrSet) -> Option<u32> {
        let reg = &self.env.schema.reg;
        let smi = reg.instances.iter().find(|i| i.sm.name == "lhsm")?;
        // lhsm_info's first attribute: archive_id
        let v = a.sm_info_of(smi.sm_info_offset)?;
        String::from_utf8_lossy(lamplighter_config::cstr(v)).trim().parse::<u32>().ok()
    }

    /// lhsm_action_callback: an archive (asynchronous) is running after
    /// its request, a release (synchronous) is done; when the request
    /// failed, the status is read again from the filesystem. A removal's
    /// entry leaves the database (SOFT_RM) after its request, or stays.
    /// (rc, or an unsupported policy's error)
    fn lhsm_action_cb(&self, si: u32, rc: i32, e: &mut Ectx) -> i32 {
        let env = self.env;
        let smi = &env.schema.reg.instances[si as usize];
        let implements = self.descr.implements.clone().unwrap_or_default().to_ascii_lowercase();
        match implements.as_slice() {
            b"archive" | b"release" => {}
            b"removed" | b"deleted" => {
                e.after_action = if rc != 0 { PostAction::None } else { PostAction::RmOne };
                return rc;
            }
            _ => return rc,
        }
        if rc == 0 {
            crate::status::set_status_attr(smi, &mut e.fresh,
                if implements == b"archive" { "archiving" } else { "released" });
        } else {
            let fspath = env.fs.lock().unwrap_or_else(|x| x.into_inner()).fid_path(&e.item.id);
            let fs_path = lamplighter_config::cstr(&env.g.fs_path).to_vec();
            let snapshot = e.fresh.clone();
            let id = e.item.id.clone();
            crate::status::get_status(&env.log, smi, &env.sm_cfgs[si as usize], &id, &fspath, &fs_path, &snapshot,
                                      &mut e.fresh);
        }
        e.after_action = PostAction::Update;
        rc
    }
}

// --- the actions that delete (stage 6f) ----------------------------------------

/// What an entry's path names now: the safety rule of
/// doc/RUST-POLICY-RUNS.md (act on the entry that was checked, not on a
/// name)
enum AtPath {
    /// nothing: the entry is gone (C's ENOENT, ignored)
    Gone,
    /// the entry: its directory (open) and its name there
    Same(DirFd, std::ffi::CString),
    /// another entry (its id)
    Other(String),
}

/// An open directory, closed when dropped
struct DirFd(i32);

impl Drop for DirFd {
    fn drop(&mut self) {
        // SAFETY: a descriptor this program opened, closed once
        unsafe { libc::close(self.0) };
    }
}

impl PolicyInfo {
    /// The entry at `path`: its directory opened, its identity read there
    /// (POSIX: inode number and the filesystem's key; Lustre: its FID);
    /// or a negative errno
    fn at_path(&self, id: &EntryId, path: &[u8]) -> Result<AtPath, i32> {
        let path = lamplighter_config::cstr(path);
        let (dir, name) = match path.iter().rposition(|&c| c == b'/') {
            Some(0) => (b"/".as_slice(), &path[1..]),
            Some(i) => (&path[..i], &path[i + 1..]),
            None => return Err(-libc::EINVAL),
        };
        if name.is_empty() || name == b"." || name == b".." {
            return Err(-libc::EINVAL);
        }
        let cdir = cpath(dir);
        // SAFETY: open(2) on a NUL-terminated path
        let fd = unsafe { libc::open(cdir.as_ptr(), libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC) };
        if fd < 0 {
            let e = errno();
            return if e == libc::ENOENT { Ok(AtPath::Gone) } else { Err(-e) };
        }
        let dirfd = DirFd(fd);
        let cname = cpath(name);
        #[cfg(not(feature = "fid"))]
        let now = {
            // SAFETY: a zeroed stat filled by fstatat(2) in an open directory
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstatat(dirfd.0, cname.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
                let e = errno();
                return if e == libc::ENOENT { Ok(AtPath::Gone) } else { Err(-e) };
            }
            let fs_key = self.env.fs.lock().unwrap_or_else(|x| x.into_inner()).fs_key;
            EntryId { fs_key, inode: st.st_ino as u64 }
        };
        #[cfg(feature = "fid")]
        let now = {
            // the name, in the directory opened (its descriptor's path)
            let p = cat!(format!("/proc/self/fd/{}/", dirfd.0).as_bytes(), name);
            match lamplighter_listmgr::lustre::path2fid(&self.env.log, &p) {
                Ok(f) => f,
                Err(rc) if rc == -libc::ENOENT => return Ok(AtPath::Gone),
                Err(rc) => return Err(rc),
            }
        };
        if now == *id {
            Ok(AtPath::Same(dirfd, cname))
        } else {
            Ok(AtPath::Other(now.to_str()))
        }
    }

    /// The path names another entry than the one the run checked: nothing
    /// done, the entry skipped and tagged invalid (PostAction::NotSame)
    fn not_same(&self, id: &EntryId, path: &[u8], other: &str, what: &str, after: &mut PostAction) -> i32 {
        self.display(LVL_EVENT, &cat!(b"'", lamplighter_config::cstr(path), format!("' is no longer entry {} \
            (it is now {other}): not {what}; entry skipped and tagged invalid", id.to_str()).as_bytes()));
        *after = PostAction::NotSame;
        0
    }

    /// unlink or rmdir of the entry at `path`, if it is still that entry
    /// (`own`; else the path as given, as C: a backend's copy):
    /// Ok(true) done or gone, Ok(false) another entry there, or a negative
    /// errno
    fn remove_entry(&self, id: &EntryId, path: &[u8], dir: bool, own: bool, after: &mut PostAction) -> Result<bool, i32> {
        let flags = if dir { libc::AT_REMOVEDIR } else { 0 };
        if !own {
            let c = cpath(path);
            // SAFETY: unlinkat(2) on a NUL-terminated path
            if unsafe { libc::unlinkat(libc::AT_FDCWD, c.as_ptr(), flags) } != 0 && errno() != libc::ENOENT {
                return Err(-errno());
            }
            return Ok(true);
        }
        match self.at_path(id, path)? {
            AtPath::Gone => Ok(true),
            AtPath::Other(other) => {
                self.not_same(id, path, &other, "removed", after);
                Ok(false)
            }
            AtPath::Same(dirfd, name) => {
                // SAFETY: unlinkat(2) of a name in an open directory
                if unsafe { libc::unlinkat(dirfd.0, name.as_ptr(), flags) } != 0 && errno() != libc::ENOENT {
                    return Err(-errno());
                }
                Ok(true)
            }
        }
    }

    /// common_unlink: the entry's name removed (one name less in the
    /// database), or the entry tagged invalid (`invalidate_dbentry`, for
    /// the next scan or changelog record to put right). (C returned
    /// positive errnos, which the run logged as "command execution
    /// failed": the error is given as such.)
    fn common_unlink(&self, id: &EntryId, a: &mut AttrSet, params: &ParamTable, after: &mut PostAction,
                     own: bool) -> i32 {
        *after = PostAction::Update;
        if !a.has(ATTR_INDEX_FULLPATH) {
            return -libc::EINVAL;
        }
        let invalidate = params.get(b"invalidate_dbentry")
            .is_some_and(|v| lamplighter_config::cvt::str2bool(&v) > 0);
        let path = a.fullpath.clone();
        match self.remove_entry(id, &path, false, own, after) {
            Err(rc) => return rc,
            Ok(false) => return 0,
            Ok(true) => {}
        }
        if invalidate {
            a.mask.set_index(ATTR_INDEX_INVALID);
            a.invalid = true;
            *after = PostAction::Update;
        } else {
            *after = PostAction::RmOne;
        }
        0
    }

    /// common_rmdir: the directory removed (and the entry from the
    /// database). The filesystem's root is never removed (not C's: C
    /// removed it when a policy selected it, as an empty directory; on a
    /// mount point, rmdir fails with EBUSY).
    fn common_rmdir(&self, id: &EntryId, a: &AttrSet, after: &mut PostAction, own: bool) -> i32 {
        *after = PostAction::Update;
        if !a.has(ATTR_INDEX_FULLPATH) {
            return -libc::EINVAL;
        }
        if own && *id == self.env.fs.lock().unwrap_or_else(|x| x.into_inner()).root_id {
            self.display(LVL_MAJOR, &cat!(b"'", lamplighter_config::cstr(&a.fullpath),
                b"' is the filesystem's root: not removed"));
            return -libc::EBUSY;
        }
        match self.remove_entry(id, &a.fullpath.clone(), true, own, after) {
            Err(rc) => rc,
            Ok(false) => 0,
            Ok(true) => {
                // no hard links for directories
                *after = PostAction::RmAll;
                0
            }
        }
    }

    /// common_move: the entry renamed to `targetpath` (its directory made
    /// as needed); the database gets its new parent, name and path
    fn common_move(&self, id: &EntryId, a: &mut AttrSet, params: &ParamTable, after: &mut PostAction, own: bool) -> i32 {
        const MOVE_TAG: &str = "move";
        let target = params.get(b"targetpath");
        let (Some(target), true) = (target, a.has(ATTR_INDEX_FULLPATH)) else {
            self.cp_log(LVL_MAJOR, b"Missing mandatory attribute to perform move operation (fullpath or targetpath)");
            *after = PostAction::Update;
            return -libc::EINVAL;
        };
        let target = lamplighter_config::cstr(&target).to_vec();
        *after = PostAction::Update;
        let rc = self.create_parent_of(&target);
        if rc != 0 && rc != -libc::EEXIST {
            return rc;
        }
        // the target's directory id
        let dir = match target.iter().rposition(|&c| c == b'/') {
            None => b".".to_vec(),
            Some(0) => b"/".to_vec(),
            Some(i) => target[..i].to_vec(),
        };
        let dir_id = match self.env.fs.lock().unwrap_or_else(|x| x.into_inner()).path2id(&self.env.log, &dir) {
            Ok(d) => d,
            Err(rc) => return rc,
        };
        let src = lamplighter_config::cstr(&a.fullpath).to_vec();
        logs::display(&self.env.log, LVL_DEBUG, MOVE_TAG, &cat!(b"rename('", src.as_slice(), b"', '",
            target.as_slice(), b"')"));
        let ctarget = cpath(&target);
        let moved = if own {
            match self.at_path(id, &src) {
                Err(rc) => Err(rc),
                // (C's rename then failed with ENOENT)
                Ok(AtPath::Gone) => Err(-libc::ENOENT),
                Ok(AtPath::Other(other)) => return self.not_same(id, &src, &other, "moved", after),
                // SAFETY: renameat(2) of a name in an open directory
                Ok(AtPath::Same(dirfd, name)) => if unsafe {
                    libc::renameat(dirfd.0, name.as_ptr(), libc::AT_FDCWD, ctarget.as_ptr())
                } != 0 { Err(-errno()) } else { Ok(()) },
            }
        } else {
            let csrc = cpath(&src);
            // SAFETY: rename(2) on NUL-terminated paths
            if unsafe { libc::rename(csrc.as_ptr(), ctarget.as_ptr()) } != 0 { Err(-errno()) } else { Ok(()) }
        };
        if let Err(rc) = moved {
            logs::display(&self.env.log, LVL_MAJOR, MOVE_TAG, &cat!(b"rename('", src.as_slice(), b"', '",
                target.as_slice(), format!("') failed: {}", crate::strerror(-rc)).as_bytes()));
            return rc;
        }
        // its new parent, name and path
        a.parent_id = dir_id;
        a.mask.set_index(ATTR_INDEX_PARENT_ID);
        a.name = target.rsplit(|&c| c == b'/').next().unwrap_or(&target).to_vec();
        a.mask.set_index(ATTR_INDEX_NAME);
        a.fullpath = target;
        a.mask.set_index(ATTR_INDEX_FULLPATH);
        0
    }
}
