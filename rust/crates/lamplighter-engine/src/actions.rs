// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood v3 (CEA): src/policies/policy_run.c
// (policy_action's actions), src/modules/mod_internal.c (action_helper,
// run_command, cb_collect_stdout), src/modules/common_actions.c
// (common_log), src/modules/alerter.c, src/modules/checker.c,
// src/modules/basic.c, src/modules/modeguard.c (enforce_mode) and
// src/common/rbh_misc.c (print_attrs).

//! The actions of a policy run that change no data (stage 6d,
//! doc/RUST-POLICY-RUNS.md): `common.log`, external commands, the
//! status managers that wrap or follow an action (`checker`, `alerter`,
//! `basic`) and `modeguard.enforce_mode` (a chmod). The others (copies,
//! deletions, Lustre HSM, backup) are refused before a run starts.

use crate::policy::PolicyInfo;
use crate::run::{Ectx, ParamTable, PostAction};
use lamplighter_config::attrs::*;
use lamplighter_config::cat;
use lamplighter_config::cvt::{format_duration_float, format_file_size};
use lamplighter_config::logs::{self, LVL_DEBUG, LVL_EVENT, LVL_MAJOR};
use lamplighter_config::policies::Action;
use lamplighter_config::smcfg::SmConfig;
use lamplighter_listmgr::attrset::AttrSet;
use lamplighter_listmgr::fsinfo::EntryId;

/// The action functions translated: a policy naming another one is refused
/// before its run starts
pub const ACTIONS: &[&str] = &["common.log", "alerter.alert", "modeguard.enforce_mode"];
/// The status managers whose part in an action is translated (none: no
/// status manager)
pub const STATUS_MANAGERS: &[&str] = &["basic", "checker", "alerter", "modeguard"];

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
            _ => {}
        }
        let id = e.item.id.clone();
        let rc = match action {
            Action::Function(name) => {
                self.display(LVL_DEBUG, &cat!(format!("{}: action: ", id.to_str()).as_bytes(), name));
                self.call_function(name, &id, &mut e.fresh, &e.params, &mut e.after_action)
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
        rc
    }

    /// an action function, by name (refused before the run for the
    /// others)
    fn call_function(&self, name: &[u8], id: &EntryId, a: &mut AttrSet, params: &ParamTable,
                     after: &mut PostAction) -> i32 {
        match name {
            b"common.log" => self.common_log(id, a, params, after),
            b"alerter.alert" => self.alerter_alert(id, a, params),
            b"modeguard.enforce_mode" => self.modeguard_enforce_mode(id, a, after),
            _ => unreachable!("action '{}' is refused before a run", String::from_utf8_lossy(name)),
        }
    }

    /// action_helper (mod_internal.c), for the status managers' executors;
    /// `out`: where a command's first output line goes
    fn action_helper(&self, action: &Action, name: &str, e: &mut Ectx, out: Option<&mut Vec<u8>>) -> i32 {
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
                self.call_function(f, &id, &mut e.fresh, &e.params, &mut e.after_action)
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
        let rc = self.action_helper(action, "check", e, Some(&mut out));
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
        let rc = self.action_helper(action, "alert", e, None);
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
