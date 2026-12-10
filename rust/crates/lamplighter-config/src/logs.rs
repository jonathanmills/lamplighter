// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/common/rbh_logs.c
// (Copyright (C) CEA/DAM, CeCILL-C).

//! DisplayLog, DisplayReport and the log streams of rbh_logs.c.
//!
//! Before InitializeLogs (while the configuration loads), lines go to
//! stderr as "YYYY/MM/DD HH:MM:SS [pid/thread] tag | message", with
//! "lamplighter" before the brackets when Log::log_procname is set,
//! non-printable characters replaced by '?', and lines cut at 2048 bytes.
//!
//! InitializeLogs ([`LogState::initialize`]) opens the streams the Log
//! module names: the log, the report, the alerts (when alert_file is set)
//! and, in changelog builds, the changelog dump. Each is stdout, stderr,
//! syslog or a file opened for appending; a file that cannot be opened is
//! replaced by stderr, with C's message. Lines then carry the program name
//! (log_procname) and the host name (log_hostname). As C's are, the
//! streams are process-wide: every copy of a [`LogState`] writes to them.
//!
//! Files are buffered as stdio buffers them, and flushed when C flushes
//! them: the log after a line of level MAJOR or above (LVL_MAJOR and every
//! more verbose level: C compares the line's level, not the threshold),
//! or 30 seconds after its last flush; a report line at once; everything
//! at exit (an atexit handler: std::process::exit runs those). Standard
//! output is one buffer, shared with the tools' output ([`stdout_write`]),
//! as C's stdout FILE is, so a log on stdout keeps C's order.
//!
//! Every 300 seconds of time(), a file stream whose name no longer exists,
//! or names another inode, is opened again: log rotation, and how a new
//! name from a configuration reload ([`set_file_name`]) takes effect.

use std::io::Write;
use crate::cat;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

pub const LVL_CRIT: i32 = 0;
pub const LVL_MAJOR: i32 = 2;
pub const LVL_EVENT: i32 = 5;
pub const LVL_VERB: i32 = 10;
pub const LVL_DEBUG: i32 = 50;
pub const LVL_FULL: i32 = 100;

const MAX_LINE_LEN: usize = 2048;

/// The part of log_config that decides how and whether a line prints.
/// The part of log_config a configuration reload changes while threads
/// log (rbh_logs.c's log_config is one process-wide structure): shared by
/// every copy of a LogState.
#[derive(Debug)]
pub struct LiveLog {
    debug_level: AtomicI32,
    log_process: AtomicBool,
    log_host: AtomicBool,
}

#[derive(Clone, Debug)]
pub struct LogState {
    live: Arc<LiveLog>,
}

impl Default for LogState {
    /// log_config's initial value in rbh_logs.c
    fn default() -> LogState {
        LogState::new(LVL_EVENT, false, false)
    }
}

impl LogState {
    /// A log state of its own (not shared with any other)
    pub fn new(debug_level: i32, log_process: bool, log_host: bool) -> LogState {
        LogState {
            live: Arc::new(LiveLog {
                debug_level: AtomicI32::new(debug_level),
                log_process: AtomicBool::new(log_process),
                log_host: AtomicBool::new(log_host),
            }),
        }
    }

    pub fn debug_level(&self) -> i32 {
        self.live.debug_level.load(Ordering::Relaxed)
    }

    /// log_config.debug_level = level (every copy of this state sees it)
    pub fn set_debug_level(&self, level: i32) {
        self.live.debug_level.store(level, Ordering::Relaxed);
    }

    pub fn log_process(&self) -> bool {
        self.live.log_process.load(Ordering::Relaxed)
    }

    pub fn set_log_process(&self, v: bool) {
        self.live.log_process.store(v, Ordering::Relaxed);
    }

    pub fn log_host(&self) -> bool {
        self.live.log_host.load(Ordering::Relaxed)
    }

    pub fn set_log_host(&self, v: bool) {
        self.live.log_host.store(v, Ordering::Relaxed);
    }

    /// InitializeLogs(program_name): the short host name, the program
    /// name, and the streams `cfg` names (see the module documentation).
    /// The tools that log to stderr whatever the configuration says
    /// (lux-du and lux-find: C sets log_config.log_file before the call)
    /// pass a copy of `cfg` with log_file = "stderr".
    pub fn initialize(&mut self, program: &[u8], cfg: &crate::modules::LogConfig) {
        initialize_logs(program, cfg);
    }
}

fn clean(line: &mut [u8]) {
    for c in line.iter_mut() {
        // isprint() in the C locale, on a signed char
        if *c != b'\n' && *c != b'\t' && !(0x20..0x7f).contains(c) {
            *c = b'?';
        }
    }
}

/// GetThreadIndex: each thread's number in the line prefix, given in the
/// order the threads first log, from 1 (C's counter is not atomic; this one
/// is)
fn thread_index() -> u32 {
    use std::sync::atomic::AtomicU32;
    static NEXT: AtomicU32 = AtomicU32::new(1);
    thread_local!(static INDEX: u32 = NEXT.fetch_add(1, Ordering::Relaxed));
    INDEX.with(|i| *i)
}

/// test that log files exist every 5 min (log rotation)
const TIME_TEST_FILE: i64 = 300;
/// flush the log at least every 30 s
const TIME_FLUSH_LOG: i64 = 30;
/// stdio's buffer for a file (st_blksize on the usual filesystems)
const BUFSIZ: usize = 4096;

fn now() -> i64 {
    // SAFETY: time(NULL)
    unsafe { libc::time(std::ptr::null_mut()) as i64 }
}

/// The streams of rbh_logs.c, in C's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Which {
    Log = 0,
    Report = 1,
    Alert = 2,
    Changelogs = 3,
}

/// log_type: RBH_LOG_DEFAULT (never opened), STDIO, SYSLOG, REGFILE
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Default,
    Stdout,
    Stderr,
    Syslog,
    File,
}

struct Stream {
    kind: Kind,
    /// f_log for a regular file (None: fopen failed, f_log is NULL)
    file: Option<std::fs::File>,
    /// what stdio holds back for the file
    buf: Vec<u8>,
    /// f_ino
    ino: Option<u64>,
}

impl Stream {
    const fn new() -> Stream {
        Stream { kind: Kind::Default, file: None, buf: Vec::new(), ino: None }
    }

    /// C's "f_log == NULL" (not syslog): lines then go to stderr, formatted
    /// as before initialisation
    fn has_no_file(&self) -> bool {
        match self.kind {
            Kind::Default => true,
            Kind::File => self.file.is_none(),
            _ => false,
        }
    }

    fn flush(&mut self) {
        match self.kind {
            Kind::File => {
                if let Some(f) = self.file.as_mut() {
                    let _ = f.write_all(&self.buf);
                }
                self.buf.clear();
            }
            Kind::Stdout => stdout_flush(),
            _ => {}
        }
    }
}

struct Streams {
    initialized: bool,
    prog: Vec<u8>,
    machine: Vec<u8>,
    /// log_config's file names, which a configuration reload changes
    names: [Vec<u8>; 4],
    s: [Stream; 4],
    /// the names the streams were opened with
    opened: [Vec<u8>; 4],
    last_test: i64,
    last_flush: i64,
    syslog_priority: i32,
    syslog_facility: i32,
    syslog_opened: bool,
    /// log_config.batch_alert_max, alert_show_attrs
    batch_alert_max: i32,
    alert_show_attrs: bool,
    /// alert_batching, and the filesystem the batched alerts are about
    batching: bool,
    batch_fs: Vec<u8>,
    /// alert_list: (title, [(entry, info)]), the newest title first
    alerts: Vec<(Vec<u8>, Vec<(Vec<u8>, Vec<u8>)>)>,
    alert_count: u32,
}

static STREAMS: Mutex<Streams> = Mutex::new(Streams {
    initialized: false,
    prog: Vec::new(),
    machine: Vec::new(),
    names: [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
    s: [Stream::new(), Stream::new(), Stream::new(), Stream::new()],
    opened: [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
    last_test: 0,
    last_flush: 0,
    syslog_priority: 0,
    syslog_facility: 0,
    syslog_opened: false,
    batch_alert_max: 1,
    alert_show_attrs: false,
    batching: false,
    batch_fs: Vec::new(),
    alerts: Vec::new(),
    alert_count: 0,
});

fn streams() -> MutexGuard<'static, Streams> {
    STREAMS.lock().unwrap_or_else(|e| e.into_inner())
}

/// write(2) all of `b` to a file descriptor
fn write_fd(fd: i32, mut b: &[u8]) {
    while !b.is_empty() {
        // SAFETY: a valid buffer and its length.
        let n = unsafe { libc::write(fd, b.as_ptr().cast(), b.len()) };
        if n <= 0 {
            if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        b = &b[n as usize..];
    }
}

// --- standard output: one buffer, as C's stdout FILE ---------------------------------

static STDOUT: Mutex<Vec<u8>> = Mutex::new(Vec::new());
static AT_EXIT: std::sync::Once = std::sync::Once::new();

fn stdout_is_tty() -> bool {
    static TTY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // SAFETY: isatty on a descriptor number.
    *TTY.get_or_init(|| unsafe { libc::isatty(1) == 1 })
}

/// Write to standard output as printf does: buffered (by line on a
/// terminal), in the one buffer the log shares when it goes to stdout.
pub fn stdout_write(b: &[u8]) {
    register_at_exit();
    let mut out = STDOUT.lock().unwrap_or_else(|e| e.into_inner());
    out.extend_from_slice(b);
    if out.len() >= BUFSIZ || (stdout_is_tty() && b.contains(&b'\n')) {
        write_fd(1, &out);
        out.clear();
    }
}

/// fflush(stdout)
pub fn stdout_flush() {
    let mut out = STDOUT.lock().unwrap_or_else(|e| e.into_inner());
    write_fd(1, &out);
    out.clear();
}

/// exit() flushes every stdio stream; std::process::exit calls exit().
/// A lock another thread holds at that moment is waited for briefly, not
/// forever (C's exit does not take the log locks either).
extern "C" fn flush_at_exit() {
    for _ in 0..50 {
        if let Ok(mut g) = STREAMS.try_lock() {
            for st in g.s.iter_mut() {
                if st.kind == Kind::File {
                    st.flush();
                }
            }
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    for _ in 0..50 {
        if let Ok(mut out) = STDOUT.try_lock() {
            write_fd(1, &out);
            out.clear();
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

fn register_at_exit() {
    // SAFETY: registering a function with no arguments.
    AT_EXIT.call_once(|| unsafe {
        libc::atexit(flush_at_exit);
    });
}

// --- InitializeLogs ------------------------------------------------------------------

/// init_log_descr
fn init_log_descr(g: &mut Streams, which: Which, logname: &[u8], facility: i32) {
    let eq = |n: &str| crate::cvt::eq_nocase(logname, n.as_bytes());
    g.opened[which as usize] = logname.to_vec();
    let st = &mut g.s[which as usize];
    st.ino = None;
    st.file = None;
    if eq("stdout") {
        st.kind = Kind::Stdout;
    } else if eq("stderr") {
        st.kind = Kind::Stderr;
    } else if eq("syslog") {
        st.kind = Kind::Syslog;
        if !g.syslog_opened {
            // openlog keeps the pointer: the name lives as long as the process
            let ident: &'static std::ffi::CStr =
                Box::leak(std::ffi::CString::new(crate::lexer::cstr(&g.prog)).unwrap_or_default().into_boxed_c_str());
            // SAFETY: a NUL-terminated name that is never freed.
            unsafe { libc::openlog(ident.as_ptr(), libc::LOG_PID, facility) };
            g.syslog_opened = true;
        }
    } else {
        st.kind = Kind::File;
        match open_append(logname) {
            Ok(f) => {
                st.ino = f.metadata().ok().map(|m| std::os::unix::fs::MetadataExt::ino(&m));
                st.file = Some(f);
            }
            Err(e) => {
                // SAFETY: strerror returns a valid C string.
                let why = unsafe { std::ffi::CStr::from_ptr(libc::strerror(e.raw_os_error().unwrap_or(0))) };
                let m = crate::cat!(b"Error opening log file ", logname, b": ", why.to_bytes(),
                    b". Logging to stderr instead.\n");
                write_fd(2, &m);
                st.kind = Kind::Stderr;
            }
        }
    }
}

/// fopen(name, "a")
fn open_append(name: &[u8]) -> std::io::Result<std::fs::File> {
    use std::os::unix::ffi::OsStrExt;
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(std::ffi::OsStr::from_bytes(crate::lexer::cstr(name)))
}

fn initialize_logs(program: &[u8], cfg: &crate::modules::LogConfig) {
    let mut machine = b"???".to_vec();
    // SAFETY: uname into a zeroed struct.
    unsafe {
        let mut u: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut u) == 0 {
            machine = std::ffi::CStr::from_ptr(u.nodename.as_ptr()).to_bytes().to_vec();
        }
    }
    // if the name is the full machine name (node.subnet.domain.ext), only
    // keep the brief name
    if let Some(dot) = machine.iter().position(|&c| c == b'.') {
        machine.truncate(dot);
    }
    register_at_exit();
    let mut g = streams();
    g.machine = machine;
    g.prog = program.to_vec();
    g.names = [cfg.log_file.clone(), cfg.report_file.clone(), cfg.alert_file.clone(), cfg.changelogs_file.clone()];
    g.syslog_priority = cfg.syslog_priority;
    g.syslog_facility = cfg.syslog_facility;
    g.batch_alert_max = cfg.batch_alert_max;
    g.alert_show_attrs = cfg.alert_show_attrs;
    init_log_descr(&mut g, Which::Log, &cfg.log_file, cfg.syslog_facility);
    init_log_descr(&mut g, Which::Report, &cfg.report_file, cfg.syslog_facility);
    if !cfg.alert_file.is_empty() {
        init_log_descr(&mut g, Which::Alert, &cfg.alert_file, cfg.syslog_facility);
    }
    if cfg!(feature = "changelogs") && !cfg.changelogs_file.is_empty() {
        init_log_descr(&mut g, Which::Changelogs, &cfg.changelogs_file, cfg.syslog_facility);
    }
    g.last_test = now();
    g.initialized = true;
}

/// A configuration reload's new file name for a stream (log_cfg_reload).
/// The stream switches to it at once: stdout, stderr, syslog or a file, as
/// at start-up; an empty name (no alert or changelog file) closes it.
/// (C only records the name, and a regular file reopens it at its next
/// check of the file names, up to 5 minutes later; a stream on stdout,
/// stderr or syslog never switched, nor did an alert or changelog file
/// first set by a reload. Fixed.)
pub fn set_file_name(which: Which, name: &[u8]) {
    let mut g = streams();
    let i = which as usize;
    g.names[i] = name.to_vec();
    if !g.initialized || g.opened[i] == name {
        return;
    }
    // fclose: what stdio held goes to the old file
    g.s[i].flush();
    if name.is_empty() {
        g.s[i] = Stream::new();
        g.opened[i].clear();
        return;
    }
    let facility = g.syslog_facility;
    init_log_descr(&mut g, which, name, facility);
}

// --- the log rotation check ----------------------------------------------------------

/// test_log_descr: a regular file whose name is gone, or names another
/// inode, is opened again
fn test_log_descr(g: &mut Streams, which: Which) {
    let i = which as usize;
    if g.s[i].kind != Kind::File {
        return;
    }
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let name = g.names[i].clone();
    let st = &mut g.s[i];
    let reopen = match std::fs::metadata(std::ffi::OsStr::from_bytes(crate::lexer::cstr(&name))) {
        // the file disappeared, or has been renamed: opening a new one
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(None),
        Err(_) => None,
        // the old log file was renamed, and a new one has been created
        Ok(m) if Some(m.ino()) != st.ino => Some(Some(m.ino())),
        Ok(_) => None,
    };
    let Some(new_ino) = reopen else { return };
    // fclose: what stdio held goes to the old file
    st.flush();
    st.file = open_append(&name).ok();
    st.ino = match new_ino {
        Some(ino) => Some(ino),
        None => st.file.as_ref().and_then(|f| f.metadata().ok()).map(|m| m.ino()),
    };
}

/// test_file_names
fn test_file_names(g: &mut Streams) {
    test_log_descr(g, Which::Log);
    test_log_descr(g, Which::Report);
    if !g.names[Which::Alert as usize].is_empty() {
        test_log_descr(g, Which::Alert);
    }
    if cfg!(feature = "changelogs") && !g.names[Which::Changelogs as usize].is_empty() {
        test_log_descr(g, Which::Changelogs);
    }
}

// --- display_line_log ----------------------------------------------------------------

/// The date and time of a line, from time() (the side-by-side tests fix it)
fn date_head(now: i64) -> Vec<u8> {
    // SAFETY: localtime_r with valid pointers.
    let (y, mo, d, h, mi, s) = unsafe {
        let t = now as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        (1900 + tm.tm_year, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
    };
    format!("{y:04}/{mo:02}/{d:02} {h:02}:{mi:02}:{s:02} ").into_bytes()
}

/// The rest of a line after its head: the message, cut to C's 2048 bytes,
/// cleaned of non-printable characters
fn finish_line(head: Vec<u8>, tag: Option<&[u8]>, msg: &[u8]) -> Vec<u8> {
    let mut head = head;
    if let Some(tag) = tag {
        head.extend_from_slice(crate::lexer::cstr(tag));
        head.extend_from_slice(b" | ");
    }
    head.truncate(MAX_LINE_LEN - 1);
    let msg = crate::lexer::cstr(msg);
    let room = MAX_LINE_LEN - head.len();
    let mut line = head;
    if msg.len() >= room {
        line.extend_from_slice(&msg[..room.saturating_sub(1)]);
        clean(&mut line);
        line.extend_from_slice(format!("... <Line truncated. Original size={}>\n", msg.len()).as_bytes());
    } else {
        line.extend_from_slice(msg);
        clean(&mut line);
        line.push(b'\n');
    }
    line
}

/// display_line_log on one stream
fn display_line(g: &mut Streams, state: &LogState, which: Which, tag: Option<&[u8]>, msg: &[u8]) {
    let now = now();
    if g.initialized {
        // periodically check if log files have been renamed
        if now - g.last_test > TIME_TEST_FILE {
            test_file_names(g);
            g.last_test = now;
        }
    }
    let i = which as usize;
    let pid_th = format!("[{}/{}] ", std::process::id(), thread_index());
    if !g.initialized || g.s[i].has_no_file() {
        // logs not initialised, or no FILE: to stderr
        let mut head = date_head(now);
        head.extend_from_slice(if state.log_process() { b"lamplighter" } else { b"" });
        head.extend_from_slice(pid_th.as_bytes());
        write_fd(2, &finish_line(head, tag, msg));
    } else if g.s[i].kind == Kind::Syslog {
        // the tag goes in the line; syslog gets it whole (not cut, not cleaned)
        let mut line = Vec::new();
        if let Some(tag) = tag {
            line.extend_from_slice(crate::lexer::cstr(tag));
            line.extend_from_slice(b" | ");
        }
        line.extend_from_slice(crate::lexer::cstr(msg));
        let line = std::ffi::CString::new(line).unwrap_or_default();
        // SAFETY: a "%s" format and a NUL-terminated string.
        unsafe { libc::syslog(g.syslog_priority, c"%s".as_ptr(), line.as_ptr()) };
    } else {
        let mut head = date_head(now);
        if state.log_process() {
            head.extend_from_slice(&g.prog);
        }
        if state.log_host() {
            head.push(b'@');
            head.extend_from_slice(&g.machine);
        }
        head.extend_from_slice(pid_th.as_bytes());
        let line = finish_line(head, tag, msg);
        let st = &mut g.s[i];
        match st.kind {
            Kind::Stdout => stdout_write(&line),
            Kind::Stderr => write_fd(2, &line),
            _ => {
                st.buf.extend_from_slice(&line);
                if st.buf.len() >= BUFSIZ {
                    st.flush();
                }
            }
        }
    }
}

/// DisplayLog(level, tag, msg)
pub fn display(state: &LogState, level: i32, tag: &str, msg: &[u8]) {
    if state.debug_level() < level {
        return;
    }
    let now = now();
    let mut g = streams();
    display_line(&mut g, state, Which::Log, Some(tag.as_bytes()), msg);
    // flush every TIME_FLUSH_LOG, and after a major error (CRIT or MAJOR),
    // to show it at once. (C tests `level >= LVL_MAJOR`: every line but the
    // CRIT ones, the most severe, was flushed. Fixed.)
    if now - g.last_flush > TIME_FLUSH_LOG || level <= LVL_MAJOR {
        g.s[Which::Log as usize].flush();
        g.last_flush = now;
    }
}

/// DisplayReport(msg): a line with no tag, always flushed
pub fn report(state: &LogState, msg: &[u8]) {
    let mut g = streams();
    display_line(&mut g, state, Which::Report, None, msg);
    g.s[Which::Report as usize].flush();
}

/// RaiseAlert(title, body): the title, then the body, as "ALERT" lines of
/// the alert file (when one is set), flushed at once so no alert is lost.
///
/// C also mailed the alert to `alert_mail` when set. Lamplighter raises no
/// system alerts (the maintainer's decision, 2026-12-08,
/// doc/RUST-POLICY-RUNS.md, question 2): the alert file keeps its line,
/// and `alert_mail` is not used.
pub fn alert(state: &LogState, title: &[u8], body: &[u8]) {
    let mut g = streams();
    if g.names[Which::Alert as usize].is_empty() {
        return;
    }
    display_line(&mut g, state, Which::Alert, Some(b"ALERT"), title);
    display_line(&mut g, state, Which::Alert, Some(b"ALERT"), body);
    g.s[Which::Alert as usize].flush();
}

// --- alert batching (Alert_StartBatching, RaiseEntryAlert, FlushAlerts) ---------

/// Alert_StartBatching: entry alerts are gathered into one summary until
/// end_alert_batching (or batch_alert_max of them), unless
/// batch_alert_max is 1. `fs_path`: the filesystem they are about.
pub fn start_alert_batching(fs_path: &[u8]) {
    let mut g = streams();
    if g.batch_alert_max == 1 {
        return;
    }
    g.batching = true;
    g.batch_fs = fs_path.to_vec();
}

/// Alert_EndBatching: the gathered alerts written as their summary
pub fn end_alert_batching(state: &LogState) {
    let mut g = streams();
    if g.batching {
        g.batching = false;
        flush_alerts(&mut g, state);
    }
}

/// A reload's batch_alert_max: the gathered alerts are written first
pub fn set_batch_alert_max(state: &LogState, v: i32) {
    let mut g = streams();
    if g.batching {
        flush_alerts(&mut g, state);
    }
    g.batch_alert_max = v;
}

/// RaiseEntryAlert(alert_name, alert_string, entry_path, entry_info): an
/// alert about an entry, gathered when batching, else written at once
/// (RaiseAlert). Never mailed: see alert().
pub fn entry_alert(state: &LogState, fs_path: &[u8], name: &[u8], alert_string: &[u8], path: &[u8], info: &[u8]) {
    let mut g = streams();
    if g.batching {
        let title = if name.is_empty() { cat!(b"unnamed alert ", alert_string) } else { name.to_vec() };
        // Alert_Add
        let k = match g.alerts.iter().position(|(t, _)| *t == title) {
            Some(k) => k,
            None => {
                g.alerts.insert(0, (title, Vec::new()));
                0
            }
        };
        g.alerts[k].1.push((path.to_vec(), info.to_vec()));
        g.alert_count += 1;
        if g.batch_alert_max > 1 && g.alert_count >= g.batch_alert_max as u32 {
            flush_alerts(&mut g, state);
        }
        return;
    }
    let title = cat!(b"Lamplighter alert (", fs_path, b" on ", g.machine.clone(), b"): ",
        if name.is_empty() { b"entry matches alert rule".as_slice() } else { name });
    let body = if g.alert_show_attrs {
        cat!(b"Entry: ", path, b"\nAlert condition: ", alert_string, b"\nEntry info:\n", info)
    } else {
        cat!(b"Entry: ", path, b"\nAlert condition: ", alert_string, b"\n")
    };
    drop(g);
    alert(state, &title, &body);
}

/// FlushAlerts: the summary of the gathered alerts in the alert file (C
/// also mailed it to alert_mail: not used, see alert())
fn flush_alerts(g: &mut Streams, state: &LogState) {
    if g.alert_count == 0 {
        return;
    }
    // SAFETY: localtime_r with valid pointers.
    let (y, mo, d, h, mi, sec) = unsafe {
        let t = now() as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        (1900 + tm.tm_year, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
    };
    let mut c = cat!(format!("Date: {y:04}/{mo:02}/{d:02} {h:02}:{mi:02}:{sec:02}\nProgram: ").as_bytes(),
        g.prog.clone(), format!(" (pid {})\nHost: ", std::process::id()).as_bytes(), g.machine.clone(),
        b"\nFilesystem: ", g.batch_fs.clone(), b"\n");
    c.extend_from_slice(b"\n===== alert summary ====\n\n");
    c.extend_from_slice(format!("{} alerts:\n", g.alert_count).as_bytes());
    for (t, l) in &g.alerts {
        c.extend_from_slice(&cat!(format!("\t* {} ", l.len()).as_bytes(), t, b"\n"));
    }
    for (t, l) in &g.alerts {
        c.extend_from_slice(&cat!(b"\n==== alert '", t, b"' ====\n\n"));
        for (e, info) in l {
            c.extend_from_slice(&cat!(e, b"\n"));
            if g.alert_show_attrs {
                c.extend_from_slice(&cat!(b"Entry info:\n", info, b"\n"));
            }
        }
    }
    g.alerts.clear();
    g.alert_count = 0;
    if g.names[Which::Alert as usize].is_empty() {
        return;
    }
    if g.s[Which::Alert as usize].kind == Kind::Syslog {
        display_line(g, state, Which::Alert, Some(b"ALERT"), b"=== ALERT REPORT ===");
        // (as C: the empty piece after the last newline is a line too)
        for line in c.split(|&b| b == b'\n') {
            display_line(g, state, Which::Alert, Some(b"ALERT"), line);
        }
    } else {
        display_line(g, state, Which::Alert, Some(b"ALERT"), &cat!(b"=== ALERT REPORT ===\n", c));
    }
    display_line(g, state, Which::Alert, Some(b"ALERT"), b"=== END OF ALERT REPORT ===");
    g.s[Which::Alert as usize].flush();
}

/// Whether a changelogs_file is set
pub fn has_changelogs_file() -> bool {
    !streams().names[Which::Changelogs as usize].is_empty()
}

/// DisplayChangelogs(msg): nothing when no changelogs_file is set
pub fn changelogs(state: &LogState, msg: &[u8]) {
    let mut g = streams();
    if g.names[Which::Changelogs as usize].is_empty() {
        return;
    }
    display_line(&mut g, state, Which::Changelogs, None, msg);
}

/// FlushLogs()
pub fn flush_all() {
    let mut g = streams();
    for st in g.s.iter_mut() {
        st.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A CRIT line is in the log file as soon as it is logged (C flushed
    /// every level but CRIT, which waited in the buffer; fixed). One test
    /// for the process-wide streams: they are initialised once.
    #[test]
    fn crit_and_major_lines_are_flushed_at_once() {
        let dir = std::env::temp_dir().join(format!("ll-logs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("log");
        let cfg = crate::modules::LogConfig {
            log_file: file.to_str().unwrap().as_bytes().to_vec(),
            report_file: b"stderr".to_vec(),
            alert_file: Vec::new(),
            ..Default::default()
        };
        let mut log = LogState::new(LVL_DEBUG, false, false);
        log.initialize(b"test", &cfg);
        // a verbose line waits in the buffer (no 30 s have passed)...
        streams().last_flush = now();
        display(&log, LVL_DEBUG, "T", b"verbose");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "");
        // ...a CRIT line is written at once, with what was waiting
        display(&log, LVL_CRIT, "T", b"critical");
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("T | verbose\n") && text.ends_with("T | critical\n"), "{text:?}");
        display(&log, LVL_MAJOR, "T", b"major");
        assert!(std::fs::read_to_string(&file).unwrap().ends_with("T | major\n"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
