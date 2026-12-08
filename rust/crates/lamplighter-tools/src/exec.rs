// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/common/param_utils.c (placeholder
// substitution: placeholder_foreach, build_cmd, subst_params,
// subst_shell_params), src/common/rbh_cmd.c (execute_shell_command) and
// src/policies/status_manager.c (sm_attr_get) (Copyright (C) CEA/DAM,
// CeCILL-C).

//! Running a command for an entry, as `lux-find -exec` does: the
//! `{placeholder}` substitution of Robinhood's actions, and spawning the
//! command through GLib (as the C code does, so a command that cannot
//! run fails with GLib's own message), its output relayed line by line.

use std::os::raw::{c_char, c_int, c_void};

use lamplighter_config::cat;
use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_DEBUG, LVL_FULL, LVL_MAJOR};
use lamplighter_config::smi::{DbType, Registry, SmAttr};
use lamplighter_listmgr::attrset::AttrSet;
use lamplighter_listmgr::fsinfo::EntryId;
use lamplighter_listmgr::schema::{mask_test, FIELD_INFOS};
use lamplighter_config::attrs::*;

use crate::{eprint, redirect_line, Out};

const PARAMS_TAG: &str = "params";
const EXEC_TAG: &str = "ExecCmd";

/// What placeholders are replaced with.
pub struct SubstCtx<'a> {
    pub log: &'a LogState,
    pub reg: &'a Registry,
    /// the entry (None: a command with no entry, as a scan's completion
    /// command)
    pub id: Option<&'a EntryId>,
    pub attrs: Option<&'a AttrSet>,
    /// additional parameters: (name, value), e.g. ("", path) for "{}"
    pub addl: &'a [(&'a [u8], Option<&'a [u8]>)],
    pub fsname: &'a [u8],
    pub fs_path: &'a [u8],
    pub cfg_path: &'a [u8],
    /// the action's parameters (looked up first), for a policy run
    pub user: Option<&'a dyn Fn(&[u8]) -> Option<Vec<u8>>>,
    /// the policy's status manager: its attributes without a prefix
    pub smi: Option<u32>,
}

/// match_varname: empty, or a letter then letters, digits, '_' or '.'
fn match_varname(s: &[u8]) -> bool {
    match s.first() {
        None => true,
        Some(c) if !c.is_ascii_alphabetic() => false,
        _ => s[1..].iter().all(|&c| c.is_ascii_alphanumeric() || c == b'_' || c == b'.'),
    }
}

/// ListMgr_PrintAttrPtr for a status manager attribute (its database text
/// parsed as parsedbtype does)
fn print_sm_value(t: DbType, raw: &[u8]) -> Vec<u8> {
    let s = String::from_utf8_lossy(lamplighter_config::cstr(raw)).into_owned();
    let int = || lamplighter_config::cvt::scan_int(raw).1;
    match t {
        DbType::Int => int().to_string().into_bytes(),
        DbType::Uint => (int() as u32).to_string().into_bytes(),
        DbType::Bool => if int() != 0 { b"1".to_vec() } else { b"0".to_vec() },
        DbType::Biguint => lamplighter_config::cvt::scan_u64(raw).1.to_string().into_bytes(),
        DbType::Bigint => s.trim().parse::<i64>().unwrap_or(0).to_string().into_bytes(),
        _ => lamplighter_config::cstr(raw).to_vec(),
    }
}

enum Lookup {
    Value(Vec<u8>),
    /// a standard parameter whose value is missing (-ENOENT, logged)
    Missing,
    NotFound,
}

/// get_fid_str with no entry
fn no_fid(ctx: &SubstCtx) -> Lookup {
    logs::display(ctx.log, LVL_MAJOR, PARAMS_TAG, b"ERROR: entry fid is not available in this context");
    Lookup::Missing
}

fn lookup(ctx: &SubstCtx, name: &[u8]) -> Lookup {
    use lamplighter_config::cvt::eq_nocase;
    // 1) user parameters (the action's)
    if let Some(v) = ctx.user.and_then(|u| u(name)) {
        return Lookup::Value(v);
    }
    let attr = |index: u32| -> Lookup {
        let Some(attrs) = ctx.attrs else {
            logs::display(ctx.log, LVL_MAJOR, PARAMS_TAG, b"ERROR: entry attributes are not available in this context");
            return Lookup::Missing;
        };
        if !mask_test(&attrs.mask, index) {
            logs::display(ctx.log, LVL_MAJOR, PARAMS_TAG, format!(
                "ERROR: missing attribute '{}' to perform variable substitution", FIELD_INFOS[index as usize].name).as_bytes());
            return Lookup::Missing;
        }
        match index {
            ATTR_INDEX_NAME => Lookup::Value(attrs.name.clone()),
            ATTR_INDEX_FULLPATH => Lookup::Value(attrs.fullpath.clone()),
            // ost_pool (Lustre builds; POSIX builds have no stripe
            // information)
            ATTR_INDEX_STRIPE_INFO => Lookup::Value(lamplighter_config::cstr(&attrs.stripe_info.pool_name).to_vec()),
            _ => Lookup::Missing,
        }
    };
    // 2) standard parameters
    if eq_nocase(name, b"name") {
        return attr(ATTR_INDEX_NAME);
    }
    if eq_nocase(name, b"path") || eq_nocase(name, b"fullpath") {
        return attr(ATTR_INDEX_FULLPATH);
    }
    if eq_nocase(name, b"fid") {
        return match ctx.id {
            Some(id) => Lookup::Value(id.nobrace().into_bytes()),
            None => no_fid(ctx),
        };
    }
    if eq_nocase(name, b"parent_fid") {
        // (C reads the attributes without checking them, which are always
        // there when the id is)
        return match (ctx.id, ctx.attrs) {
            (Some(_), Some(a)) => Lookup::Value(a.parent_id.nobrace().into_bytes()),
            _ => no_fid(ctx),
        };
    }
    if eq_nocase(name, b"ost_pool") {
        return attr(ATTR_INDEX_STRIPE_INFO);
    }
    if eq_nocase(name, b"fsname") {
        return Lookup::Value(ctx.fsname.to_vec());
    }
    if eq_nocase(name, b"fsroot") || eq_nocase(name, b"fspath") {
        return Lookup::Value(ctx.fs_path.to_vec());
    }
    if eq_nocase(name, b"cfg") {
        return Lookup::Value(ctx.cfg_path.to_vec());
    }
    // 3) additional parameters (the last one of a name wins)
    let mut val = None;
    for (n, v) in ctx.addl {
        if eq_nocase(n, name) {
            val = *v;
        }
    }
    if let Some(v) = val {
        return Lookup::Value(v.to_vec());
    }
    // 4) status manager attributes: "<instance>.<attribute>", or the
    // context's status manager's
    if name.contains(&b'.') || ctx.smi.is_some() {
        match ctx.reg.attr_get(ctx.log, ctx.smi, name) {
            Some(SmAttr::Status { smi }) => {
                // (with no entry, C dereferences a NULL attribute set: not
                // tested, doc/RUST-PLAN.md)
                return Lookup::Value(ctx.attrs.and_then(|a| a.status_of(smi)).map(|s| s.to_vec()).unwrap_or_default());
            }
            Some(SmAttr::Info { def, index, .. }) => {
                return Lookup::Value(ctx.attrs.and_then(|a| a.sm_info_of(index)).map(|v| print_sm_value(def.db_type, v))
                    .unwrap_or_default());
            }
            None => {}
        }
    }
    Lookup::NotFound
}

/// quote_shell_arg: between single quotes, each ' as '\''
pub fn quote_shell_arg(arg: &[u8]) -> Vec<u8> {
    let mut out = vec![b'\''];
    for &c in arg {
        if c == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(c);
        }
    }
    out.push(b'\'');
    out
}

/// subst_params(str, descr, ..., quote=false, strict_braces=true)
fn subst_params(ctx: &SubstCtx, s: &[u8], descr: &str) -> Option<Vec<u8>> {
    subst_params_ext(ctx, s, descr, false, true)
}

/// subst_params: the placeholders of `s` replaced (`quote`: each value
/// quoted for a shell; `strict`: braces must pair, and every {...} be a
/// placeholder, else anything that is not a name is left as is)
pub fn subst_params_ext(ctx: &SubstCtx, s: &[u8], descr: &str, quote: bool, strict: bool) -> Option<Vec<u8>> {
    let crit = |m: Vec<u8>| logs::display(ctx.log, LVL_CRIT, PARAMS_TAG, &m);
    let find = |c: u8, from: usize| s[from..].iter().position(|&x| x == c).map(|p| p + from);
    let mut out = Vec::new();
    let mut last = 0;
    let mut pass = 0;
    loop {
        let begin = find(b'{', pass);
        let (begin, end) = if strict {
            let end = find(b'}', pass);
            let Some(begin) = begin else {
                if end.is_some() {
                    crit(cat!(b"ERROR: unexpected '}' near '", &s[pass..], b"' in ", descr));
                    return None;
                }
                break;
            };
            let Some(end) = end else {
                crit(cat!(b"ERROR: unmatched '{' in ", descr));
                return None;
            };
            if end < begin {
                crit(cat!(b"ERROR: unexpected '}' near '", &s[pass..=begin], b"' in ", descr));
                return None;
            }
            (begin, end)
        } else {
            let Some(begin) = begin else { break };
            // the first '}' after the '{' (none: the rest is as is)
            let Some(end) = find(b'}', begin) else { break };
            (begin, end)
        };
        let name = &s[begin + 1..end];
        if !match_varname(name) {
            if strict {
                crit(cat!(b"Unexpected variable syntax near '", &s[begin..=end], b"' in ", descr));
                return None;
            }
            // not a placeholder: look further
            pass = begin + 1;
            continue;
        }
        // build_cmd
        if begin > last {
            out.extend_from_slice(&s[last..begin]);
        }
        match lookup(ctx, name) {
            Lookup::Value(v) if quote => out.extend_from_slice(&quote_shell_arg(lamplighter_config::cstr(&v))),
            Lookup::Value(v) => out.extend_from_slice(lamplighter_config::cstr(&v)),
            Lookup::Missing => return None,
            Lookup::NotFound => {
                crit(cat!(b"ERROR: unexpected variable '", name, b"' in ", descr));
                return None;
            }
        }
        last = end + 1;
        pass = end + 1;
    }
    if last < s.len() {
        out.extend_from_slice(&s[last..]);
    }
    logs::display(ctx.log, LVL_FULL, PARAMS_TAG, &cat!(b"'", s, b"'->'", out, b"' in ", descr));
    Some(out)
}

/// subst_shell_params: each word of a command, its placeholders replaced
/// (strict braces, no quoting). Err(-EINVAL) when one cannot be.
pub fn subst_shell_params(ctx: &SubstCtx, cmd: &[Vec<u8>], descr: &str) -> Result<Vec<Vec<u8>>, i32> {
    if cmd.is_empty() {
        return Err(-libc::EINVAL);
    }
    let mut out = Vec::with_capacity(cmd.len());
    for (i, w) in cmd.iter().enumerate() {
        let v = subst_params(ctx, w, descr).ok_or(-libc::EINVAL)?;
        logs::display(ctx.log, LVL_FULL, PARAMS_TAG, &cat!(format!("[{i}] '"), w, b"'->'", v, b"' in ", descr));
        out.push(v);
    }
    Ok(out)
}

#[repr(C)]
struct GError {
    domain: u32,
    code: c_int,
    message: *mut c_char,
}

/// G_SPAWN_DO_NOT_REAP_CHILD | G_SPAWN_SEARCH_PATH
const SPAWN_FLAGS: c_int = (1 << 1) | (1 << 2);

#[link(name = "glib-2.0")]
extern "C" {
    #[allow(clippy::too_many_arguments)]
    fn g_spawn_async_with_pipes(working_directory: *const c_char, argv: *mut *mut c_char, envp: *mut *mut c_char,
                                flags: c_int, child_setup: *mut c_void, user_data: *mut c_void, child_pid: *mut c_int,
                                standard_input: *mut c_int, standard_output: *mut c_int, standard_error: *mut c_int,
                                error: *mut *mut GError) -> c_int;
    fn g_error_free(e: *mut GError);
}

/// child_status2errno
fn child_status2errno(status: i32) -> (i32, &'static str) {
    if libc::WIFEXITED(status) {
        return match libc::WEXITSTATUS(status) {
            0 => (0, "no error"),
            126 => (-libc::EPERM, "permissions problem or command is not an executable"),
            127 => (-libc::ENOENT, "command not found"),
            128 => (-libc::EINVAL, "invalid argument to exit"),
            rc => (rc, "non-zero exit status"),
        };
    }
    if libc::WIFSIGNALED(status) {
        return (-libc::EINTR, "command terminated by signal");
    }
    (-libc::EIO, "unexpected error")
}

/// execute_shell_command(cmd, cb_redirect_all): run a command, its
/// standard output lines written to `out`, its error lines to stderr.
pub fn execute_shell_command(log: &LogState, cmd: &[Vec<u8>], out: &mut Out) -> i32 {
    execute_shell_command_cb(log, cmd, &mut |stream, line| {
        let l = redirect_line(line);
        if stream == libc::STDOUT_FILENO { out.write(&l) } else { eprint(&l) }
    })
}

/// cb_stderr_to_log(level): a command's error lines in the log, at
/// `level` (its standard output is dropped), without their newline. (C
/// cuts the last byte whatever it is: a last line with no newline lost its
/// last character. Fixed.)
pub fn cb_stderr_to_log(log: &LogState, level: i32, stream: i32, line: &[u8]) {
    if stream != libc::STDERR_FILENO || log.debug_level() < level {
        return;
    }
    logs::display(log, level, EXEC_TAG, crate::chomp(line));
}

/// execute_shell_command: run a command, each line of its output passed
/// to `cb` with its stream (STDOUT_FILENO, STDERR_FILENO).
pub fn execute_shell_command_cb(log: &LogState, cmd: &[Vec<u8>], cb: &mut dyn FnMut(i32, &[u8])) -> i32 {
    logs::display(log, LVL_DEBUG, EXEC_TAG, &cat!(b"Spawning external command \"", cmd[0], b"\""));
    let cargs: Vec<std::ffi::CString> = cmd.iter()
        .map(|w| std::ffi::CString::new(lamplighter_config::cstr(w)).expect("no NUL")).collect();
    let mut argv: Vec<*mut c_char> = cargs.iter().map(|c| c.as_ptr() as *mut c_char).collect();
    argv.push(std::ptr::null_mut());
    let (mut pid, mut fd_out, mut fd_err): (c_int, c_int, c_int) = (0, -1, -1);
    let mut err: *mut GError = std::ptr::null_mut();
    // SAFETY: argv is NULL-terminated and outlives the call; GLib sets the
    // pid and pipes on success, err on failure.
    let ok = unsafe {
        g_spawn_async_with_pipes(std::ptr::null(), argv.as_mut_ptr(), std::ptr::null_mut(), SPAWN_FLAGS,
            std::ptr::null_mut(), std::ptr::null_mut(), &mut pid, std::ptr::null_mut(), &mut fd_out, &mut fd_err, &mut err)
    };
    if ok == 0 {
        // SAFETY: on failure, err is a valid GError.
        let msg = unsafe {
            let m = std::ffi::CStr::from_ptr((*err).message).to_bytes().to_vec();
            g_error_free(err);
            m
        };
        logs::display(log, LVL_MAJOR, EXEC_TAG, &cat!(b"Failed to execute \"", cmd.join(&b' '), b"\": ", msg));
        return -libc::ECHILD;
    }
    // read both outputs line by line until they close
    let mut fds = [libc::pollfd { fd: fd_out, events: libc::POLLIN, revents: 0 },
                   libc::pollfd { fd: fd_err, events: libc::POLLIN, revents: 0 }];
    let mut bufs: [Vec<u8>; 2] = [Vec::new(), Vec::new()];
    let mut open = 2;
    let mut chunk = [0u8; 4096];
    let mut emit = |k: usize, line: &[u8]| cb(if k == 0 { libc::STDOUT_FILENO } else { libc::STDERR_FILENO }, line);
    while open > 0 {
        // SAFETY: two valid pollfd entries.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if n < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        for k in 0..2 {
            if fds[k].fd < 0 || fds[k].revents == 0 {
                continue;
            }
            // SAFETY: reading into a local buffer from our pipe.
            let r = unsafe { libc::read(fds[k].fd, chunk.as_mut_ptr() as *mut c_void, chunk.len()) };
            if r > 0 {
                bufs[k].extend_from_slice(&chunk[..r as usize]);
                while let Some(nl) = bufs[k].iter().position(|&c| c == b'\n') {
                    let line: Vec<u8> = bufs[k].drain(..=nl).collect();
                    emit(k, &line);
                }
            } else {
                if !bufs[k].is_empty() {
                    let line = std::mem::take(&mut bufs[k]);
                    emit(k, &line);
                }
                // SAFETY: closing our end of the pipe.
                unsafe { libc::close(fds[k].fd) };
                fds[k].fd = -1;
                open -= 1;
            }
        }
    }
    let mut status: c_int = 0;
    // SAFETY: the child GLib spawned without reaping it.
    unsafe { libc::waitpid(pid, &mut status, 0) };
    logs::display(log, LVL_DEBUG, EXEC_TAG, format!("Child {pid} terminated with {status}").as_bytes());
    let mut rc = 0;
    if status != 0 {
        let (r, msg) = child_status2errno(status);
        rc = r;
        logs::display(log, LVL_DEBUG, EXEC_TAG, format!("Command failed ({rc}): {msg}").as_bytes());
    }
    rc
}
