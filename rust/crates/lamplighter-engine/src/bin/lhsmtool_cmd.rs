// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/tools/lhsmtool_cmd.c (Copyright (C)
// 2014-2015 CEA/DAM, Henri Doreau; CeCILL-C).

//! lhsmtool_cmd (stage 7): a Lustre/HSM copytool that runs a command per
//! request. It registers with the coordinator for the given archives,
//! takes the requests (archive, restore, remove) and runs, for each, the
//! command the configuration names ([commands] in /etc/lhsm_cmd.conf, a
//! GLib key file), with {fd} the data descriptor, {fid} the data FID and
//! {ctdata} the request's data; it reports the progress (the descriptor's
//! offset) every --update-interval seconds, then the command's result.
//!
//! Not tested against a real HSM (the test filesystem has none; see the
//! release notes): its command line, configuration and start-up errors
//! are compared with C's on the stand-in Lustre.

use std::ffi::{CStr, CString};
use std::io::Write;
use std::os::raw::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, Ordering};
use std::sync::{mpsc, Arc, Mutex};

const REPORT_INTERVAL_DEFAULT: i32 = 30;
const CONFIG_FILE_DEFAULT: &str = "/etc/lhsm_cmd.conf";
const CFG_GROUP_COMMANDS: &str = "commands";
const FANOUT_DEFAULT: i32 = 8;
/// LL_HSM_MAX_ARCHIVE (sizeof(uint32_t) * 8)
const LL_HSM_MAX_ARCHIVE: usize = 32;
const MAX_OBD_NAME: usize = 128;
// enum llapi_message_level
const LLAPI_MSG_ERROR: c_int = 2;
const LLAPI_MSG_INFO: c_int = 5;
const LLAPI_MSG_DEBUG: c_int = 6;
const LLAPI_MSG_NO_ERRNO: c_int = 0x10;
// enum hsm_copytool_action
const HSMA_NONE: u32 = 10;
const HSMA_ARCHIVE: u32 = 20;
const HSMA_RESTORE: u32 = 21;
const HSMA_REMOVE: u32 = 22;
const HSMA_CANCEL: u32 = 23;
/// sizeof(struct hsm_action_item), packed
const HAI_SIZE: usize = 72;
/// offsetof(struct hsm_action_list, hal_fsname), packed
const HAL_FSNAME_OFFSET: usize = 32;

/// struct lu_fid
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct LuFid {
    seq: u64,
    oid: u32,
    ver: u32,
}

impl LuFid {
    fn nobrace(&self) -> String {
        format!("{:#x}:{:#x}:{:#x}", self.seq, self.oid, self.ver)
    }
}

/// struct hsm_extent
#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
struct HsmExtent {
    offset: u64,
    length: u64,
}

/// struct hsm_action_item (packed), without its data
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct Hai {
    len: u32,
    action: u32,
    fid: LuFid,
    dfid: LuFid,
    extent: HsmExtent,
    cookie: u64,
    gid: u64,
}

#[link(name = "lustreapi")]
extern "C" {
    fn llapi_error(level: c_int, err: c_int, fmt: *const c_char, ...);
    fn llapi_msg_set_level(level: c_int);
    fn llapi_error_callback_set(cb: *const c_void) -> *const c_void;
    fn llapi_hsm_log_error();
    fn llapi_search_fsname(path: *const c_char, fsname: *mut c_char) -> c_int;
    fn llapi_get_mdt_index_by_fid(fd: c_int, fid: *const LuFid, mdt: *mut c_int) -> c_int;
    fn llapi_hsm_register_event_fifo(path: *const c_char) -> c_int;
    fn llapi_hsm_unregister_event_fifo(path: *const c_char) -> c_int;
    fn llapi_hsm_copytool_register(ct: *mut *mut c_void, mnt: *const c_char, count: c_int, archives: *mut c_int,
                                   rfd_flags: c_int) -> c_int;
    fn llapi_hsm_copytool_unregister(ct: *mut *mut c_void) -> c_int;
    fn llapi_hsm_copytool_recv(ct: *mut c_void, hal: *mut *mut u8, msgsize: *mut c_int) -> c_int;
    fn llapi_hsm_action_begin(hcp: *mut *mut c_void, ct: *const c_void, hai: *const u8, mdt: c_int, oflags: c_int,
                              is_error: bool) -> c_int;
    fn llapi_hsm_action_end(hcp: *mut *mut c_void, he: *const HsmExtent, hp_flags: c_int, errval: c_int) -> c_int;
    fn llapi_hsm_action_progress(hcp: *mut c_void, he: *const HsmExtent, total: u64, hp_flags: c_int) -> c_int;
    fn llapi_hsm_action_get_fd(hcp: *const c_void) -> c_int;
}

#[link(name = "glib-2.0")]
extern "C" {
    fn g_key_file_new() -> *mut c_void;
    fn g_key_file_free(k: *mut c_void);
    fn g_key_file_load_from_file(k: *mut c_void, file: *const c_char, flags: c_int, err: *mut *mut GError) -> c_int;
    fn g_key_file_has_group(k: *mut c_void, group: *const c_char) -> c_int;
    fn g_key_file_get_string(k: *mut c_void, group: *const c_char, key: *const c_char, err: *mut *mut GError)
                             -> *mut c_char;
    fn g_free(p: *mut c_void);
    fn g_error_free(e: *mut GError);
}

extern "C" {
    fn psignal(sig: c_int, s: *const c_char);
}

#[repr(C)]
struct GError {
    domain: u32,
    code: c_int,
    message: *mut c_char,
}

/// struct options
struct Options {
    daemonize: bool,
    dry_run: bool,
    abort_on_error: bool,
    verbose: c_int,
    fanout: i32,
    report_int: i32,
    archive_id: Vec<c_int>,
    config: String,
    event_fifo: Option<CString>,
    mnt: Vec<u8>,
    mnt_fd: c_int,
}

static CMD_NAME: Mutex<String> = Mutex::new(String::new());
static STOP: AtomicBool = AtomicBool::new(false);
static ERR_MAJOR: AtomicI32 = AtomicI32::new(0);
/// the copytool's handle, for the signal handler
static CTDATA: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
/// the event fifo's path (a leaked C string), for the signal handler
static FIFO: AtomicPtr<c_char> = AtomicPtr::new(std::ptr::null_mut());

fn ct_now() -> f64 {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    d.as_secs() as f64 + 0.000001 * d.subsec_micros() as f64
}

fn gettid() -> i64 {
    // SAFETY: the gettid system call
    unsafe { libc::syscall(libc::SYS_gettid) }
}

/// llapi_error with the copytool's prefix ("<time> <name>[<tid>]: ")
fn log(level: c_int, rc: c_int, msg: &str) {
    let name = CMD_NAME.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let line = format!("{:.6} {}[{}]: {}", ct_now(), name, gettid(), msg);
    let c = CString::new(line.replace('\0', "")).unwrap_or_default();
    // SAFETY: a "%s" format and its one C string
    unsafe { llapi_error(level, rc, b"%s\0".as_ptr() as *const c_char, c.as_ptr()) };
}

fn log_error(rc: c_int, msg: &str) {
    log(LLAPI_MSG_ERROR, rc, msg);
}

fn log_debug(msg: &str) {
    log(LLAPI_MSG_DEBUG | LLAPI_MSG_NO_ERRNO, 0, msg);
}

fn atoi(s: &[u8]) -> c_int {
    let c = CString::new(lamplighter_config::cstr(s)).unwrap_or_default();
    // SAFETY: atoi(3) on a C string
    unsafe { libc::atoi(c.as_ptr()) }
}

fn dfid(f: &LuFid) -> String {
    format!("[{}]", f.nobrace())
}

/// hsm_copytool_action2name
fn action2name(a: u32) -> &'static str {
    match a {
        HSMA_NONE => "NOOP",
        HSMA_ARCHIVE => "ARCHIVE",
        HSMA_RESTORE => "RESTORE",
        HSMA_REMOVE => "REMOVE",
        HSMA_CANCEL => "CANCEL",
        _ => "UNKNOWN",
    }
}

fn usage(rc: i32) -> ! {
    let name = CMD_NAME.lock().unwrap_or_else(|e| e.into_inner()).clone();
    print!(" Usage: {name} [options] <lustre_mount_point>\n   --daemon\t\t  Daemon mode, run in background\n   \
        --abort-on-error\t  Abort operation on major error\n   -A, --archive <#>\t  Archive number (repeatable)\n   \
        --dry-run\t\t  Don't run, just show what would be done\n   -f, --event-fifo <path>   Write events stream to \
        fifo\n   -F, --fanout <n>\t  Max parallel commands (number of threads)\n   -q, --quiet\t\t  Produce less \
        verbose output\n   -u, --update-interval <s> Interval between progress reports sent\n\t\t\t     to \
        Coordinator\n   -v, --verbose\t  Produce more verbose output\n");
    let _ = std::io::stdout().flush();
    std::process::exit(rc);
}

extern "C" {
    #[link_name = "optarg"]
    static mut OPTARG: *mut c_char;
    #[link_name = "optind"]
    static mut OPTIND: c_int;
}

/// ct_parseopts
fn parse_opts(args: &[Vec<u8>]) -> Result<Options, c_int> {
    let mut o = Options { daemonize: false, dry_run: false, abort_on_error: false, verbose: LLAPI_MSG_INFO,
        fanout: FANOUT_DEFAULT, report_int: REPORT_INTERVAL_DEFAULT, archive_id: Vec::new(),
        config: CONFIG_FILE_DEFAULT.to_string(), event_fifo: None, mnt: Vec::new(), mnt_fd: -1 };
    // (the flags C's table sets through pointers, as values of their own)
    const ABORT: c_int = 1000;
    const DAEMON: c_int = 1001;
    const DRY: c_int = 1002;
    let long: &[(&str, c_int, c_int)] = &[("abort-on-error", 0, ABORT), ("abort_on_error", 0, ABORT),
        ("archive", 1, b'A' as c_int), ("daemon", 0, DAEMON), ("config", 1, b'c' as c_int),
        ("event-fifo", 1, b'f' as c_int), ("event_fifo", 1, b'f' as c_int), ("dry-run", 0, DRY),
        ("fanout", 1, b'F' as c_int), ("help", 0, b'h' as c_int), ("quiet", 0, b'q' as c_int),
        ("update-interval", 1, b'u' as c_int), ("update_interval", 1, b'u' as c_int), ("verbose", 0, b'v' as c_int)];
    let names: Vec<CString> = long.iter().map(|(n, _, _)| CString::new(*n).expect("name")).collect();
    let mut longopts: Vec<libc::option> = names.iter().zip(long).map(|(n, (_, a, v))| libc::option {
        name: n.as_ptr(), has_arg: *a, flag: std::ptr::null_mut(), val: *v }).collect();
    longopts.push(libc::option { name: std::ptr::null(), has_arg: 0, flag: std::ptr::null_mut(), val: 0 });
    let cargs: Vec<CString> = args.iter().map(|a| CString::new(lamplighter_config::cstr(a)).expect("arg")).collect();
    let mut argv: Vec<*mut c_char> = cargs.iter().map(|a| a.as_ptr() as *mut c_char).collect();
    argv.push(std::ptr::null_mut());
    // SAFETY: getopt's state, reset as C does
    unsafe { OPTIND = 0 };
    loop {
        // SAFETY: argv NUL-terminated, the table ends with a zeroed entry
        let c = unsafe { libc::getopt_long(argv.len() as c_int - 1, argv.as_mut_ptr(),
            b"A:c:f:hqu:v\0".as_ptr() as *const c_char, longopts.as_ptr(), std::ptr::null_mut()) };
        if c == -1 {
            break;
        }
        // SAFETY: getopt's optarg
        let arg: Vec<u8> = unsafe { if OPTARG.is_null() { Vec::new() } else { CStr::from_ptr(OPTARG).to_bytes().to_vec() } };
        match c {
            c if c == b'A' as c_int => {
                if o.archive_id.len() >= LL_HSM_MAX_ARCHIVE || atoi(&arg) >= LL_HSM_MAX_ARCHIVE as c_int {
                    let rc = -libc::E2BIG;
                    log_error(rc, &format!("archive number must be lessthan {LL_HSM_MAX_ARCHIVE}"));
                    return Err(rc);
                }
                o.archive_id.push(atoi(&arg));
            }
            c if c == b'c' as c_int => o.config = String::from_utf8_lossy(&arg).into_owned(),
            c if c == b'f' as c_int => o.event_fifo = CString::new(arg).ok(),
            c if c == b'F' as c_int => {
                o.fanout = atoi(&arg);
                if o.fanout < 1 {
                    let rc = -libc::EINVAL;
                    log_error(rc, &format!("bad value for -F '{}'", String::from_utf8_lossy(&arg)));
                    return Err(rc);
                }
            }
            c if c == b'h' as c_int => usage(0),
            c if c == b'q' as c_int => o.verbose -= 1,
            c if c == b'u' as c_int => {
                o.report_int = atoi(&arg);
                if o.report_int < 0 {
                    let rc = -libc::EINVAL;
                    log_error(rc, &format!("bad value for -u '{}'", String::from_utf8_lossy(&arg)));
                    return Err(rc);
                }
            }
            c if c == b'v' as c_int => o.verbose += 1,
            ABORT => o.abort_on_error = true,
            DAEMON => o.daemonize = true,
            DRY => o.dry_run = true,
            _ => return Err(-libc::EINVAL),
        }
    }
    // SAFETY: getopt's optind
    let optind = unsafe { OPTIND } as usize;
    if args.len() != optind + 1 {
        let rc = -libc::EINVAL;
        log_error(rc, "no mount point specified");
        return Err(rc);
    }
    // (argv as getopt permuted it)
    // SAFETY: a pointer into argv
    o.mnt = unsafe { CStr::from_ptr(argv[optind]) }.to_bytes().to_vec();
    Ok(o)
}

/// ct_path_lustre
fn path_lustre(mnt: &[u8], fid: &LuFid) -> String {
    format!("{}/.lustre/fid/{}", String::from_utf8_lossy(mnt), fid.nobrace())
}

/// The copytool's state shared by its threads
struct Ct {
    opt: Options,
    commands: [Option<String>; 4],
}

/// The registered copytool's handle (CTDATA)
fn ctdata() -> *mut c_void {
    CTDATA.load(Ordering::SeqCst)
}

fn command_of(ct: &Ct, a: u32) -> Option<&str> {
    match a {
        HSMA_ARCHIVE => ct.commands[0].as_deref(),
        HSMA_RESTORE => ct.commands[1].as_deref(),
        HSMA_REMOVE => ct.commands[2].as_deref(),
        HSMA_CANCEL => ct.commands[3].as_deref(),
        _ => None,
    }
}

impl Ct {
    /// ct_begin_restore (ct_begin: mdt -1, no flags)
    fn begin(&self, hcp: &mut *mut c_void, hai: &[u8], h: &Hai, mdt: c_int, oflags: c_int) -> c_int {
        // SAFETY: the item's bytes, the copytool's handle
        let rc = unsafe { llapi_hsm_action_begin(hcp, ctdata(), hai.as_ptr(), mdt, oflags, false) };
        if rc < 0 {
            let fid = h.fid;
            log_error(rc, &format!("llapi_hsm_action_begin() on '{}' failed", path_lustre(&self.opt.mnt, &fid)));
        }
        rc
    }

    /// ct_fini
    fn fini(&self, hcp: &mut *mut c_void, hai: &[u8], h: &Hai, hp_flags: c_int, ct_rc: c_int) -> c_int {
        let (fid, cookie, extent) = (h.fid, h.cookie, h.extent);
        log_debug(&format!("Action completed, notifying coordinator cookie={cookie:#x}, FID={}, hp_flags={hp_flags} \
            err={}", dfid(&fid), -ct_rc));
        let lstr = path_lustre(&self.opt.mnt, &fid);
        if hcp.is_null() {
            // SAFETY: as begin
            let rc = unsafe { llapi_hsm_action_begin(hcp, ctdata(), hai.as_ptr(), -1, 0, true) };
            if rc < 0 {
                log_error(rc, &format!("llapi_hsm_action_begin() on '{lstr}' failed"));
                return rc;
            }
        }
        // SAFETY: the action's handle and extent
        let rc = unsafe { llapi_hsm_action_end(hcp, &extent, hp_flags, ct_rc.abs()) };
        if rc == -libc::ECANCELED {
            log_error(rc, &format!("completed action on '{lstr}' has been canceled: cookie={cookie:#x}, FID={}",
                dfid(&fid)));
        } else if rc < 0 {
            log_error(rc, &format!("llapi_hsm_action_end on '{lstr}' failed"));
        } else {
            log_debug(&format!("llapi_hsm_action_end on '{lstr}' ok (rc={rc})"));
        }
        rc
    }

    /// ct_build_cmd: the command, {fd}, {fid} and {ctdata} replaced
    fn build_cmd(&self, a: u32, hai: &[u8], h: &Hai, fd: c_int) -> Option<String> {
        let format = command_of(self, a)?;
        let dfid_s = dfid(&{ h.dfid });
        let data = &hai[HAI_SIZE..(h.len as usize).min(hai.len())];
        // hai_data_expandable: printable data only
        // SAFETY: isprint(3)
        let expandable = data.iter().all(|&c| unsafe { libc::isprint(c as c_int) } != 0);
        let ctdata = if expandable { String::from_utf8_lossy(data).into_owned() } else { String::new() };
        Some(format.replace("{fd}", &fd.to_string()).replace("{fid}", &dfid_s).replace("{ctdata}", &ctdata))
    }

    /// ct_hsm_io_cmd: one request: the action begun, its command run (the
    /// progress reported every report interval), the action ended with the
    /// command's result
    fn io_cmd(&self, a: u32, hai: &[u8]) -> c_int {
        // SAFETY: the item holds at least a struct hsm_action_item
        let h: Hai = unsafe { std::ptr::read_unaligned(hai.as_ptr() as *const Hai) };
        let fid = h.fid;
        let mut hcp: *mut c_void = std::ptr::null_mut();
        let mut retcode: c_int = -1;
        let mut fd: c_int = -1;
        'run: {
            if a == HSMA_ARCHIVE || a == HSMA_REMOVE {
                let rc = self.begin(&mut hcp, hai, &h, -1, 0);
                if rc < 0 {
                    log_error(rc, &format!("ct_begin failed for {}", dfid(&fid)));
                    ERR_MAJOR.fetch_add(1, Ordering::SeqCst);
                    break 'run;
                }
            } else if a == HSMA_RESTORE {
                let mut mdt: c_int = -1;
                // SAFETY: the mount point's descriptor and the FID
                let rc = unsafe { llapi_get_mdt_index_by_fid(self.opt.mnt_fd, &fid, &mut mdt) };
                if rc < 0 {
                    log_error(rc, &format!("cannot get MDT index for {}", dfid(&fid)));
                    ERR_MAJOR.fetch_add(1, Ordering::SeqCst);
                    break 'run;
                }
                let rc = self.begin(&mut hcp, hai, &h, mdt, 0);
                if rc < 0 {
                    log_error(rc, &format!("cannot start restore operation for {}", dfid(&fid)));
                    ERR_MAJOR.fetch_add(1, Ordering::SeqCst);
                    break 'run;
                }
            }
            // SAFETY: the action's handle
            fd = unsafe { llapi_hsm_action_get_fd(hcp) };
            let cmd = self.build_cmd(a, hai, &h, fd);
            if let Some(c) = &cmd {
                log_debug(&format!("Running {} command: '{c}'", action2name(a)));
            }
            let Some(cmd) = cmd.filter(|_| !self.opt.dry_run) else {
                ERR_MAJOR.fetch_add(1, Ordering::SeqCst);
                break 'run;
            };
            let av = match lamplighter_config::policies::glib::shell_parse_argv(cmd.as_bytes()) {
                Ok(av) => av,
                Err(msg) => {
                    log_error(libc::EINVAL, &format!("Invalid cmd '{cmd}': {}", String::from_utf8_lossy(&msg)));
                    ERR_MAJOR.fetch_add(1, Ordering::SeqCst);
                    break 'run;
                }
            };
            use std::os::unix::ffi::OsStrExt;
            let mut child = match std::process::Command::new(std::ffi::OsStr::from_bytes(&av[0]))
                .args(av[1..].iter().map(|x| std::ffi::OsStr::from_bytes(x))).spawn() {
                Ok(c) => c,
                Err(e) => {
                    log_error(libc::ECHILD, &format!("Cannot spawn subprocess: Failed to execute child process \
                        \u{201c}{}\u{201d} ({})", String::from_utf8_lossy(&av[0]), e));
                    ERR_MAJOR.fetch_add(1, Ordering::SeqCst);
                    break 'run;
                }
            };
            // cmd_progress_timer_cb, every report interval while the
            // command runs; cmd_termination_cb at its end
            let mut he = HsmExtent { offset: h.extent.offset, length: 0 };
            let mut last_pos: i64 = 0;
            let mut reporting = true;
            let interval = std::time::Duration::from_secs(self.opt.report_int as u64);
            let mut next = std::time::Instant::now() + interval;
            loop {
                match child.try_wait() {
                    Ok(Some(st)) => {
                        use std::os::unix::process::ExitStatusExt;
                        retcode = match st.code() {
                            Some(0) => 0,
                            Some(n) => {
                                log_debug(&format!("command failed with exit status {n}"));
                                -libc::ECHILD
                            }
                            None => {
                                let _ = st.signal();
                                log_debug("command failed w/o exit status)");
                                -libc::ECHILD
                            }
                        };
                        break;
                    }
                    Ok(None) => {}
                    Err(_) => {
                        retcode = -libc::ECHILD;
                        break;
                    }
                }
                let now = std::time::Instant::now();
                if reporting && now >= next {
                    // SAFETY: lseek(2) on the action's descriptor
                    let pos = unsafe { libc::lseek(fd, 0, libc::SEEK_CUR) };
                    if pos < 0 {
                        let rc = -std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                        log_error(rc, &format!("cmd_progress_timer_cb: lseek failed for {}", dfid(&fid)));
                        reporting = false;
                    } else {
                        if pos > last_pos {
                            he.length = pos as u64 - he.offset;
                            last_pos = pos;
                        }
                        let total = he.length;
                        // SAFETY: the action's handle and extent
                        let rc = unsafe { llapi_hsm_action_progress(hcp, &he, total, 0) };
                        if rc != 0 {
                            log_error(rc, &format!("llapi_hsm_action_progress failed for {}", dfid(&fid)));
                            reporting = false;
                        } else {
                            he.offset = pos as u64;
                        }
                    }
                    next = now + interval;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        // (the restore's volatile file is closed after the action ends)
        let rc = self.fini(&mut hcp, hai, &h, 0, retcode);
        if fd >= 0 {
            // SAFETY: closing the action's descriptor
            unsafe { libc::close(fd) };
        }
        rc
    }
}

/// handler: SIGINT and SIGTERM
extern "C" fn handler(sig: c_int) {
    STOP.store(true, Ordering::SeqCst);
    // SAFETY: as C's handler: psignal, the copytool unregistered, _exit
    unsafe {
        psignal(sig, b"exiting\0".as_ptr() as *const c_char);
        let mut ct = CTDATA.load(Ordering::SeqCst);
        llapi_hsm_copytool_unregister(&mut ct);
        let fifo = FIFO.load(Ordering::SeqCst);
        if !fifo.is_null() {
            llapi_hsm_unregister_event_fifo(fifo);
        }
        libc::_exit(1);
    }
}

/// ct_load_cfg_file: the commands, from the [commands] group
fn load_cfg(config: &str) -> Result<[Option<String>; 4], c_int> {
    let path = CString::new(config).unwrap_or_default();
    let group = CString::new(CFG_GROUP_COMMANDS).expect("group");
    // SAFETY: GLib's key file, freed below
    unsafe {
        let keys = g_key_file_new();
        let mut err: *mut GError = std::ptr::null_mut();
        let r = if g_key_file_load_from_file(keys, path.as_ptr(), 0, &mut err) == 0 {
            let msg = CStr::from_ptr((*err).message).to_string_lossy().into_owned();
            g_error_free(err);
            let rc = -libc::EINVAL;
            log_error(rc, &format!("cannot load configuration at '{config}': {msg}"));
            Err(rc)
        } else if g_key_file_has_group(keys, group.as_ptr()) == 0 {
            let rc = -libc::EINVAL;
            log_error(rc, &format!("Missing group '{CFG_GROUP_COMMANDS}'"));
            Err(rc)
        } else {
            let get = |k: &str| {
                let key = CString::new(k).expect("key");
                let v = g_key_file_get_string(keys, group.as_ptr(), key.as_ptr(), std::ptr::null_mut());
                if v.is_null() {
                    None
                } else {
                    let s = CStr::from_ptr(v).to_string_lossy().into_owned();
                    g_free(v as *mut c_void);
                    Some(s)
                }
            };
            Ok([get("archive"), get("restore"), get("remove"), get("cancel")])
        };
        g_key_file_free(keys);
        r
    }
}

/// ct_run: register, then hand each request to the workers
fn run(ct: &Ct, tx: &mpsc::Sender<Vec<u8>>, fs_name: &[u8]) -> c_int {
    if ct.opt.daemonize {
        // SAFETY: daemon(3)
        if unsafe { libc::daemon(1, 1) } < 0 {
            let rc = -std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            log_error(rc, "cannot daemonize");
            return rc;
        }
    }
    if let Some(f) = &ct.opt.event_fifo {
        // SAFETY: a C string; the logs then go to the fifo too
        let rc = unsafe { llapi_hsm_register_event_fifo(f.as_ptr()) };
        if rc < 0 {
            log_error(rc, "failed to register event fifo");
            return rc;
        }
        FIFO.store(f.clone().into_raw(), Ordering::SeqCst);
        // SAFETY: liblustreapi's own callback
        unsafe { llapi_error_callback_set(llapi_hsm_log_error as *const c_void) };
    }
    let mnt = CString::new(ct.opt.mnt.clone()).unwrap_or_default();
    let mut archives = ct.opt.archive_id.clone();
    let mut handle: *mut c_void = std::ptr::null_mut();
    // SAFETY: the mount point and the archives' array
    let rc = unsafe { llapi_hsm_copytool_register(&mut handle, mnt.as_ptr(), archives.len() as c_int,
        archives.as_mut_ptr(), 0) };
    if rc < 0 {
        log_error(rc, "cannot start copytool interface");
        return rc;
    }
    CTDATA.store(handle, Ordering::SeqCst);
    // SAFETY: signal dispositions
    unsafe {
        let mut act: libc::sigaction = std::mem::zeroed();
        act.sa_sigaction = handler as *const () as usize;
        if libc::sigaction(libc::SIGINT, &act, std::ptr::null_mut()) < 0
            || libc::sigaction(libc::SIGTERM, &act, std::ptr::null_mut()) < 0 {
            let rc = -std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            log_error(rc, "cannot set signal handler for SIGINT/SIGTERM");
            return rc;
        }
        act.sa_sigaction = libc::SIG_IGN;
        if libc::sigaction(libc::SIGPIPE, &act, std::ptr::null_mut()) < 0 {
            let rc = -std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            log_error(rc, "cannot ignore signal SIGPIPE");
            return rc;
        }
    }
    let mut rc;
    loop {
        log_debug("waiting for message from kernel");
        let mut hal: *mut u8 = std::ptr::null_mut();
        let mut msgsize: c_int = 0;
        // SAFETY: the copytool's handle; the list stays valid until the
        // next call
        rc = unsafe { llapi_hsm_copytool_recv(handle, &mut hal, &mut msgsize) };
        if rc == -libc::ESHUTDOWN {
            log_debug("shutting down");
            break;
        } else if rc < 0 {
            let _ = writeln!(std::io::stderr(), "cannot receive action list: {}", lamplighter_engine::strerror(-rc));
            ERR_MAJOR.fetch_add(1, Ordering::SeqCst);
            if ct.opt.abort_on_error {
                break;
            }
            continue;
        }
        // SAFETY: the list's packed header, its NUL-terminated name, then
        // its items, as liblustreapi returned them
        unsafe {
            let count = std::ptr::read_unaligned(hal.add(4) as *const u32);
            let archive = std::ptr::read_unaligned(hal.add(24) as *const u32);
            let name = CStr::from_ptr(hal.add(HAL_FSNAME_OFFSET) as *const c_char).to_bytes().to_vec();
            log_debug(&format!("copytool fs={} archive#={archive} item_count={count}", String::from_utf8_lossy(&name)));
            if name != fs_name {
                rc = -libc::EINVAL;
                log_error(rc, &format!("'{}' invalid fs name, expecting: {}", String::from_utf8_lossy(&name),
                    String::from_utf8_lossy(fs_name)));
                ERR_MAJOR.fetch_add(1, Ordering::SeqCst);
                if ct.opt.abort_on_error {
                    break;
                }
                continue;
            }
            let mut off = HAL_FSNAME_OFFSET + (name.len() + 1).div_ceil(8) * 8;
            for i in 1..=count {
                if off > msgsize as usize {
                    rc = -libc::EPROTO;
                    log_error(rc, &format!("'{}' item {i} past end of message!", String::from_utf8_lossy(&ct.opt.mnt)));
                    ERR_MAJOR.fetch_add(1, Ordering::SeqCst);
                    break;
                }
                let len = std::ptr::read_unaligned(hal.add(off) as *const u32) as usize;
                let item = std::slice::from_raw_parts(hal.add(off), len).to_vec();
                let _ = tx.send(item);
                off += len.div_ceil(8) * 8;
            }
        }
        if ct.opt.abort_on_error && ERR_MAJOR.load(Ordering::SeqCst) != 0 {
            log_debug("copytool aborting on error");
            break;
        }
    }
    STOP.store(true, Ordering::SeqCst);
    // SAFETY: the copytool's handle
    unsafe { llapi_hsm_copytool_unregister(&mut handle) };
    if let Some(f) = &ct.opt.event_fifo {
        // SAFETY: a C string
        unsafe { llapi_hsm_unregister_event_fifo(f.as_ptr()) };
    }
    rc
}

/// subproc_mgr_main: a worker, one request at a time
fn worker(ct: Arc<Ct>, rx: Arc<Mutex<mpsc::Receiver<Vec<u8>>>>) {
    while !STOP.load(Ordering::SeqCst) {
        let item = match rx.lock().unwrap_or_else(|e| e.into_inner()).recv() {
            Ok(i) => i,
            Err(_) => return,
        };
        if item.len() < HAI_SIZE {
            log_error(libc::EPROTO, "Invalid record (ignoring)");
            continue;
        }
        let action = u32::from_ne_bytes([item[4], item[5], item[6], item[7]]);
        match action {
            HSMA_ARCHIVE | HSMA_RESTORE | HSMA_REMOVE => {
                ct.io_cmd(action, &item);
            }
            HSMA_CANCEL => log_error(libc::ENOTSUP, "Operation not implemented"),
            _ => {}
        }
        let _ = std::io::stderr().flush();
    }
}

fn main() {
    let args: Vec<Vec<u8>> = std::env::args_os().map(|a| { use std::os::unix::ffi::OsStrExt; a.as_bytes().to_vec() })
        .collect();
    let base = args[0].rsplit(|&c| c == b'/').next().unwrap_or(&args[0]);
    *CMD_NAME.lock().unwrap_or_else(|e| e.into_inner()) = String::from_utf8_lossy(&base[..base.len().min(4095)])
        .into_owned();
    let opt = match parse_opts(&args) {
        Ok(o) => o,
        Err(rc) => {
            let name = CMD_NAME.lock().unwrap_or_else(|e| e.into_inner()).clone();
            eprintln!("try '{name} --help' for more information");
            std::process::exit(-rc);
        }
    };
    // ct_setup
    // SAFETY: liblustreapi's message level
    unsafe { llapi_msg_set_level(opt.verbose) };
    let commands = match load_cfg(&opt.config) {
        Ok(c) => c,
        Err(rc) => std::process::exit(-rc),
    };
    let mut ct = Ct { opt, commands };
    // ct_producer_setup
    let mut fs_name = vec![0u8; MAX_OBD_NAME + 1];
    let mnt = CString::new(ct.opt.mnt.clone()).unwrap_or_default();
    // SAFETY: the mount point and a buffer of MAX_OBD_NAME + 1 bytes
    let rc = unsafe { llapi_search_fsname(mnt.as_ptr(), fs_name.as_mut_ptr() as *mut c_char) };
    if rc < 0 {
        log_error(rc, &format!("cannot find a Lustre filesystem mounted at '{}'", String::from_utf8_lossy(&ct.opt.mnt)));
        std::process::exit(-rc);
    }
    let fs_name = lamplighter_config::cstr(&fs_name).to_vec();
    // SAFETY: open(2) on a C string
    ct.opt.mnt_fd = unsafe { libc::open(mnt.as_ptr(), libc::O_RDONLY) };
    if ct.opt.mnt_fd < 0 {
        let rc = -std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        log_error(rc, &format!("cannot open mount point at '{}'", String::from_utf8_lossy(&ct.opt.mnt)));
        std::process::exit(-rc);
    }
    // the workers (subproc_mgr_main), then the producer (ct_run)
    let ct = Arc::new(ct);
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let rx = Arc::new(Mutex::new(rx));
    for _ in 0..ct.opt.fanout {
        let (ct, rx) = (ct.clone(), rx.clone());
        std::thread::Builder::new().name("subproc_mgr_main".into()).spawn(move || worker(ct, rx)).expect("thread");
    }
    let rc = run(&ct, &tx, &fs_name);
    std::process::exit(-rc);
}
