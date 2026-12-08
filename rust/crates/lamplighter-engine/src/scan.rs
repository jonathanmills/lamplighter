// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/fs_scan/fs_scan.c and fs_scan_main.c
// (Copyright (C) CEA/DAM, CeCILL-C).

//! The filesystem scan (FS_Scan): `nb_threads_scan` threads walk from
//! the root (or down to a partial scan's root, or the scan_only
//! directories), one directory (task) at a time, deepest first; each entry
//! goes to the pipeline. A directory's task ends once its own entries and
//! all its subdirectories' tasks are done (C's task tree), and the root's
//! end ends the scan: the scan variables, and the removal of what was not
//! seen (RM_OLD_ENTRIES).

use std::ffi::CString;

use lamplighter_config::reload::setting;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use lamplighter_config::attrs::*;
use lamplighter_config::cat;
use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_DEBUG, LVL_EVENT, LVL_FULL, LVL_MAJOR, LVL_VERB};
use lamplighter_config::modules::{GlobalConfig, LmgrConfig};
use lamplighter_config::scancfg::FsScanConfig;
use lamplighter_listmgr::attrset::{stat2attrs, AttrSet};
use lamplighter_listmgr::fsinfo::EntryId;
use lamplighter_listmgr::lmgr::{vars, Lmgr};
use lamplighter_listmgr::matching::{self, Match, MatchCtx};

use crate::entryproc::EntryProcessor;
use crate::pipeline::{GcOp, Op, STAGE_GET_INFO_DB, STAGE_RM_OLD_ENTRIES};
use crate::{now, strerror, FSSCAN_TAG};

/// RBH_PATH_MAX
const PATH_MAX: usize = 4096;

/// MAX_TASK_DEPTH: the stack does not order tasks deeper than this
const MAX_TASK_DEPTH: usize = 255;

/// A directory to read (robinhood_task_t)
struct Task {
    path: Vec<u8>,
    /// the parent's id (its dir_id, which the root's task learns when it
    /// is processed)
    parent_id: EntryId,
    /// its name in its parent, to open it from the parent's descriptor
    relpath: Option<Vec<u8>>,
    depth: u32,
    dir_id: EntryId,
    dir_md: libc::stat,
    parent: Option<Arc<Task>>,
    partial_scan_root: Option<Vec<u8>>,
    /// the open directory, kept until the task is freed (its children
    /// open theirs from it)
    fd: AtomicI32,
    /// child_list (how many) and task_finished
    tree: Mutex<(usize, bool)>,
}

impl Drop for Task {
    /// FreeTask
    fn drop(&mut self) {
        let fd = self.fd.load(Ordering::Relaxed);
        if fd != -1 {
            // SAFETY: the descriptor this task opened, closed once
            unsafe { libc::close(fd) };
        }
    }
}

/// A scan thread's information (thread_scan_info_t)
#[derive(Clone, Default)]
struct ThreadInfo {
    last_action: i64,
    /// current_task != NULL
    busy: bool,
    /// current_task (for the hang watchdog), and whether its hang was
    /// reported
    task: Option<std::sync::Weak<Task>>,
    hang_reported: bool,
    entries_handled: u32,
    entries_errors: u32,
    time_consumed: Duration,
    last_processing_time: Duration,
}

/// The task stack (task_stack_t): tasks by depth
struct Stack {
    at_depth: Vec<Vec<Arc<Task>>>,
    max_task_depth: usize,
    count: usize,
    /// the scan threads are asked to end
    stop: bool,
}

/// The scan's statistics and state (fs_scan.c's globals under lock_scan)
struct ScanState {
    is_first_scan: bool,
    scan_start_time: i64,
    accurate_start: Instant,
    threads: Vec<ThreadInfo>,
    usage_max: f64,
    scan_interval: i64,
    /// root_task != NULL
    running: bool,
    last_scan_time: i64,
    last_duration: i64,
    last_scan_complete: bool,
    /// nb_hang_total: scan operations that timed out
    nb_hang: u32,
}

/// The scan
pub struct Scanner<'a> {
    pub log: LogState,
    pub g: &'a GlobalConfig,
    pub cfg: &'a FsScanConfig,
    pub lmgr_cfg: &'a LmgrConfig,
    pub fs_key: u64,
    pub numbers: bool,
    pub partial_scan_root: Option<Vec<u8>>,
    /// for the completion command's placeholders: the status managers,
    /// the filesystem name and the configuration file
    pub reg: Option<&'a lamplighter_config::smi::Registry>,
    pub fsname: Vec<u8>,
    pub cfg_path: Vec<u8>,
    /// the filesystem (its .lustre directories, FID builds)
    pub fs: lamplighter_listmgr::fsinfo::FsInfo,
    /// is_lustre_fs
    pub is_lustre: bool,
    /// fsdev
    root_dev: AtomicU64,
    /// fsscan_flags & RUNFLG_NO_GC (a directory that cannot be read sets it)
    nogc: AtomicBool,
    noatime_permitted: AtomicBool,
    st: Mutex<ScanState>,
    stack: Mutex<Stack>,
    /// sem_tasks
    stack_cv: Condvar,
    /// scan_finished and one_shot_cond
    finished: Mutex<bool>,
    finished_cv: Condvar,
    /// the threads' force_stop (Robinhood_StopScanModule sets it for all)
    force_stop: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn cs(s: &[u8]) -> CString {
    CString::new(lamplighter_config::cstr(s)).unwrap_or_default()
}

fn lstat(path: &[u8]) -> Result<libc::stat, i32> {
    // SAFETY: a valid path and output buffer.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::lstat(cs(path).as_ptr(), &mut st) != 0 {
            return Err(-errno());
        }
        Ok(st)
    }
}

fn stat(path: &[u8]) -> Result<libc::stat, i32> {
    // SAFETY: a valid path and output buffer.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::stat(cs(path).as_ptr(), &mut st) != 0 {
            return Err(-errno());
        }
        Ok(st)
    }
}

/// rh_basename
fn basename(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|&c| c == b'/') {
        Some(i) => &path[i + 1..],
        None => path,
    }
}

/// The first path component of `root` after `dir` (partial scans and
/// scan_only directories)
fn next_name(dir: &[u8], root: &[u8]) -> Vec<u8> {
    let mut rest = &root[dir.len().min(root.len())..];
    while rest.first() == Some(&b'/') {
        rest = &rest[1..];
    }
    match rest.iter().position(|&c| c == b'/') {
        Some(i) => rest[..i].to_vec(),
        None => rest.to_vec(),
    }
}

impl<'a> Scanner<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(log: LogState, g: &'a GlobalConfig, cfg: &'a FsScanConfig, lmgr_cfg: &'a LmgrConfig, fs_key: u64,
               root_dev: u64, partial_scan_root: Option<Vec<u8>>, nogc: bool) -> Scanner<'a> {
        let st = ScanState {
            is_first_scan: false, scan_start_time: 0, accurate_start: Instant::now(),
            threads: vec![ThreadInfo::default(); cfg.nb_threads_scan as usize], usage_max: 50.0, scan_interval: 0,
            running: false, last_scan_time: 0, last_duration: 0, last_scan_complete: false, nb_hang: 0,
        };
        let stack = Stack { at_depth: vec![Vec::new(); MAX_TASK_DEPTH + 1], max_task_depth: 0, count: 0, stop: false };
        Scanner {
            log, g, cfg, lmgr_cfg, fs_key, numbers: g.uid_gid_as_numbers, partial_scan_root, reg: None,
            fsname: Vec::new(), cfg_path: Vec::new(), fs: Default::default(), is_lustre: false, root_dev: AtomicU64::new(root_dev), nogc: AtomicBool::new(nogc),
            noatime_permitted: AtomicBool::new(true), st: Mutex::new(st), stack: Mutex::new(stack),
            stack_cv: Condvar::new(), finished: Mutex::new(false), finished_cv: Condvar::new(),
            force_stop: AtomicBool::new(false),
        }
    }

    /// InsertTask_to_Stack
    fn insert_task(&self, task: Arc<Task>) {
        let prof = (task.depth as usize).min(MAX_TASK_DEPTH);
        let mut s = lock(&self.stack);
        s.at_depth[prof].push(task);
        if prof > s.max_task_depth {
            s.max_task_depth = prof;
        }
        s.count += 1;
        self.stack_cv.notify_one();
    }

    /// GetTask_from_Stack: the deepest task, the last one pushed at that
    /// depth (None once the scan threads are asked to end)
    fn get_task(&self) -> Option<Arc<Task>> {
        let mut s = lock(&self.stack);
        while s.count == 0 && !s.stop {
            s = self.stack_cv.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        if s.stop {
            return None;
        }
        let d = s.max_task_depth;
        let task = s.at_depth[d].pop().expect("a task at the highest depth");
        s.count -= 1;
        if s.at_depth[d].is_empty() {
            s.max_task_depth = (0..=d).rev().find(|&i| !s.at_depth[i].is_empty()).unwrap_or(0);
        }
        Some(task)
    }

    /// signal_scan_finished
    fn signal_scan_finished(&self) {
        *lock(&self.finished) = true;
        self.finished_cv.notify_all();
    }

    fn display(&self, level: i32, msg: &[u8]) {
        logs::display(&self.log, level, FSSCAN_TAG, msg);
    }

    fn root_name(&self) -> Vec<u8> {
        self.partial_scan_root.clone().unwrap_or_else(|| self.g.fs_path.clone())
    }

    /// UpdateMaxUsage: the adaptive scan interval, recorded in VARS
    fn update_max_usage(&self) {
        let Ok(mut lmgr) = Lmgr::init_access(self.lmgr_cfg, &self.log) else {
            self.display(LVL_MAJOR, b"WARNING: can't update usage stats");
            return;
        };
        let mut st = lock(&self.st);
        if let Ok(v) = lmgr.get_var(vars::USAGE_MAX) {
            if let Ok(f) = String::from_utf8_lossy(&v).trim().parse::<f64>() {
                st.usage_max = f;
            }
        }
        let (min, max) = (setting::min_scan_interval(self.cfg.min_scan_interval) as f64,
                          setting::max_scan_interval(self.cfg.max_scan_interval) as f64);
        st.scan_interval = (min + (100.0 - st.usage_max) * 0.01 * (max - min)) as i64;
        let interval = st.scan_interval;
        drop(st);
        let _ = lmgr.set_var(vars::SCAN_INTERVAL, (interval as u64).to_string().as_bytes());
        let _ = lmgr.flush_commit();
    }

    /// FSScan_Start, FSScan_Wait: the scan threads and the starter thread
    /// (one Robinhood_CheckScanDeadlines, for --once), then wait for the
    /// end of the scan, and end the scan threads.
    pub fn run<'s>(&'s self, ep: &'s EntryProcessor, scope: &'s std::thread::Scope<'s, '_>) {
        let threads: Vec<_> = (0..self.cfg.nb_threads_scan).map(|i| scope.spawn(move || self.thr_scan(i, ep))).collect();
        let starter = scope.spawn(move || {
            self.display(LVL_VERB, b"Launching FS Scan starter thread");
            let rc = self.check_scan_deadlines();
            if rc != 0 {
                self.display(LVL_CRIT, format!("Error {rc} checking FS Scan status").as_bytes());
                // (C would wait forever for a scan that did not start)
                self.signal_scan_finished();
            }
        });
        let _ = starter.join();
        let mut f = lock(&self.finished);
        while !*f {
            f = self.finished_cv.wait(f).unwrap_or_else(|e| e.into_inner());
        }
        drop(f);
        // (C's scan threads wait for a next task until the process ends)
        lock(&self.stack).stop = true;
        self.stack_cv.notify_all();
        for t in threads {
            let _ = t.join();
        }
    }

    /// FSScan_Start, daemon mode: the scan threads, and the starter
    /// thread checking the deadlines every `spooler_check_interval`, until
    /// the scan is stopped (the threads end with the process)
    pub fn run_daemon<'s>(&'s self, ep: &'s EntryProcessor, scope: &'s std::thread::Scope<'s, '_>) {
        for i in 0..self.cfg.nb_threads_scan {
            scope.spawn(move || self.thr_scan(i, ep));
        }
        scope.spawn(move || {
            self.display(LVL_VERB, b"Launching FS Scan starter thread");
            while !self.force_stop.load(Ordering::Relaxed) {
                let rc = self.check_scan_deadlines();
                if rc != 0 {
                    self.display(LVL_CRIT, format!("Error {rc} checking FS Scan status").as_bytes());
                }
                crate::rh_sleep(setting::spooler_check_interval(self.cfg.spooler_check_interval));
            }
        });
    }

    /// Robinhood_CheckScanDeadlines: start a scan when it is time (the
    /// scan interval after a complete scan, the retry delay after an
    /// incomplete one), or watch the running one for threads that hang
    fn check_scan_deadlines(&self) -> i32 {
        use lamplighter_config::cvt::format_duration;
        self.update_max_usage();
        let (last_scan_time, last_duration, complete, running, start, last_action, interval) = {
            let st = lock(&self.st);
            let la = st.threads.iter().filter(|t| t.busy).map(|t| t.last_action).fold(0, i64::max);
            (st.last_scan_time, st.last_duration, st.last_scan_complete, st.running,
             if st.running { st.scan_start_time } else { 0 }, if st.running { la } else { 0 }, st.scan_interval)
        };
        self.display(LVL_FULL, &cat!(b"Verifying scan deadlines for ", self.g.fs_path));
        let t = now();
        if last_scan_time != 0 {
            self.display(LVL_DEBUG, &cat!(format!("last scan done in {} s: ", last_duration as u32).as_bytes(),
                strftime(last_scan_time), b" (", if complete { b"complete".as_slice() } else { b"partial" }, b")"));
        }
        if running {
            self.display(LVL_DEBUG, &cat!(b"scan running: started at ", strftime(start), b", last action: ",
                strftime(last_action)));
        }
        let retry = setting::scan_retry_delay(self.cfg.scan_retry_delay);
        if !running && ((complete && t - last_scan_time >= interval) || (!complete && t - last_scan_time >= retry)) {
            if complete {
                self.display(LVL_MAJOR, &cat!(b"Starting scan of ", self.root_name(),
                    b" (current scan interval is ", format_duration(interval), b")"));
            } else {
                self.display(LVL_MAJOR, &cat!(b"Starting scan of ", self.root_name()));
            }
            let rc = self.start_scan();
            if rc != 0 {
                self.display(LVL_CRIT, &cat!(b"Error in StartScan on ", self.g.fs_path));
                return rc;
            }
        } else if running {
            self.check_hangs(t, start, last_action);
        }
        0
    }

    /// The running scan's hang checks (`scan_op_timeout`): a thread
    /// inactive that long is reported, and the daemon exits if
    /// `exit_on_timeout` is set; a scan with no thread working is
    /// abnormal: the daemon exits.
    ///
    /// C cancelled a thread that hung (pthread_cancel) and started a new
    /// one, which ended the hung task as failed. Cancelling a thread in
    /// the middle of a filesystem call, or holding a lock, is not safe
    /// (and not possible in Rust): the thread is reported, counted (once
    /// per task), and left to finish; `exit_on_timeout` is the way to
    /// restart a daemon whose scan is blocked.
    fn check_hangs(&self, t: i64, start: i64, last_action: i64) {
        let timeout = setting::scan_op_timeout(self.cfg.scan_op_timeout);
        let mut nb_assigned = 0;
        let n = lock(&self.st).threads.len();
        for i in 0..n {
            let (busy, la, task, reported) = {
                let st = lock(&self.st);
                let th = &st.threads[i];
                (th.busy, th.last_action, th.task.as_ref().and_then(|w| w.upgrade()), th.hang_reported)
            };
            if busy {
                nb_assigned += 1;
            }
            let Some(task) = task else { continue };
            if !busy || timeout == 0 || t - la <= timeout || reported {
                continue;
            }
            self.display(LVL_VERB, &cat!(format!("Scan thread #{i} looks stuck in ").as_bytes(), task.path));
            let terminating = task.parent.is_none() && {
                let tr = lock(&task.tree);
                tr.1 && tr.0 == 0
            };
            if terminating {
                self.display(LVL_VERB, &cat!(format!("Actually, thread #{i} is currently updating candidate list of ")
                    .as_bytes(), self.g.fs_path));
                continue;
            }
            self.display(LVL_MAJOR, &cat!(format!("Hang of thread #{i} while it was scanning ").as_bytes(), task.path,
                format!(" (inactive for {} sec)", t - la).as_bytes()));
            if setting::exit_on_timeout(self.cfg.exit_on_timeout) {
                self.display(LVL_CRIT, b"exit_on_timeout is set in config file => EXITING");
                logs::flush_all();
                std::process::exit(libc::ETIMEDOUT);
            }
            let mut st = lock(&self.st);
            st.nb_hang += 1;
            st.threads[i].entries_errors += 1;
            st.threads[i].hang_reported = true;
        }
        if nb_assigned == 0 && timeout != 0 && t - last_action > timeout && t - start > timeout {
            self.display(LVL_CRIT, &cat!(b"A scan on ", self.g.fs_path,
                b" is supposed to be running, but no threads are active. Anormal situation. Exiting."));
            logs::flush_all();
            std::process::exit(1);
        }
    }

    /// Thr_scan: take a task, process it, end it
    fn thr_scan(&self, index: u32, ep: &EntryProcessor) {
        let i = index as usize;
        while !self.force_stop.load(Ordering::Relaxed) {
            self.display(LVL_FULL, format!("ThrScan-{index}: Waiting for a task").as_bytes());
            let Some(task) = self.get_task() else { break };
            // skip it if the thread was requested to stop
            if self.force_stop.load(Ordering::Relaxed) {
                break;
            }
            {
                let mut st = lock(&self.st);
                st.threads[i].busy = true;
                st.threads[i].last_action = now();
                st.threads[i].task = Some(Arc::downgrade(&task));
                st.threads[i].hang_reported = false;
            }
            let (mut nb_entries, mut nb_errors) = (0u32, 0u32);
            self.display(LVL_FULL, &cat!(format!("ThrScan-{index}: Processing ").as_bytes(), task.path,
                format!(" (depth {})", task.depth).as_bytes()));
            let t = Instant::now();
            let rc = self.process_one_task(ep, &task, &mut nb_entries, &mut nb_errors);
            let diff = t.elapsed();
            {
                let mut st = lock(&self.st);
                let th = &mut st.threads[i];
                th.time_consumed += diff;
                th.entries_handled += nb_entries;
                th.entries_errors += nb_errors;
                if nb_entries > 0 {
                    th.last_processing_time = diff / nb_entries;
                }
            }
            self.recursive_task_termination(i, ep, task, rc == 0 && !self.force_stop.load(Ordering::Relaxed));
        }
        // check scan termination status
        let idle = {
            let mut st = lock(&self.st);
            st.threads[i].busy = false;
            st.threads[i].task = None;
            st.threads.iter().all(|t| !t.busy)
        };
        if idle && self.force_stop.load(Ordering::Relaxed) {
            self.signal_scan_finished();
        }
        // (for a stop waiting for idle threads)
        self.finished_cv.notify_all();
    }

    /// Robinhood_StopScanModule (FSScan_Terminate): stop the scan threads,
    /// wait for those working, and record the scan as aborted
    pub fn stop(&self) {
        let running = lock(&self.st).running;
        self.force_stop.store(true, Ordering::Relaxed);
        self.display(LVL_EVENT, b"Stop request has been sent to all scan threads");
        // wait for the threads still working (they see the stop request
        // between two entries). C waited on its "scan finished" flag,
        // which in daemon mode stayed set from the first moment all the
        // threads were idle: from then on, the stop did not wait.
        let mut f = lock(&self.finished);
        while !lock(&self.st).threads.iter().all(|t| !t.busy) {
            f = self.finished_cv.wait_timeout(f, Duration::from_millis(100)).unwrap_or_else(|e| e.into_inner()).0;
        }
        drop(f);
        if running {
            match Lmgr::init_access(self.lmgr_cfg, &self.log) {
                Ok(mut lmgr) => {
                    let _ = lmgr.set_var(vars::LAST_SCAN_END_TIME, (now() as u64).to_string().as_bytes());
                    let _ = lmgr.set_var(vars::LAST_SCAN_STATUS, vars::SCAN_STATUS_ABORTED.as_bytes());
                    let _ = lmgr.flush_commit();
                }
                Err(_) => self.display(LVL_MAJOR, b"WARNING: not able to update scan stats"),
            }
        }
    }

    /// FSScan_DumpStats
    pub fn dump_stats(&self) {
        let s = |msg: Vec<u8>| logs::display(&self.log, LVL_MAJOR, "STATS", &msg);
        self.update_max_usage();
        let (last_scan_time, last_duration, complete, interval, running, start) = {
            let st = lock(&self.st);
            (st.last_scan_time, st.last_duration, st.last_scan_complete, st.scan_interval, st.running, st.scan_start_time)
        };
        let (last_action, scanned, errors, avg, cur) = self.stats();
        use lamplighter_config::cvt::{format_duration, format_duration_float};
        s(b"======== FS scan statistics =========".to_vec());
        if last_scan_time != 0 {
            s(cat!(b"last scan  = ", strftime(last_scan_time)));
            s(cat!(b"duration    = ", format_duration(last_duration), format!(" ({} s)", last_duration as u32).as_bytes()));
            s(cat!(b"status      = ", if complete { b"complete".as_slice() } else { b"incomplete" }));
        }
        if interval != 0 {
            s(cat!(b"current scan interval = ", format_duration_float(interval)));
        }
        if running {
            let t = now();
            s(b"scan is running:".to_vec());
            s(cat!(b"     started at : ", strftime(start), b" (", format_duration_float(t - start), b" ago)"));
            s(cat!(b"     last action: ", strftime(last_action), b" (", format_duration_float(t - last_action), b" ago)"));
            if scanned > 0 {
                s(format!("     progress   : {scanned} entries scanned ({errors} errors)").into_bytes());
                let speed = if cur > 0.0 { (1000.0 / cur) * self.cfg.nb_threads_scan as f64 } else { 0.0 };
                s(format!("     inst. speed (potential): {speed:9.2} entries/sec ({cur:4.2} ms/entry/thread)").into_bytes());
                if t - start > 0 {
                    s(format!("     avg. speed  (effective): {:9.2} entries/sec ({avg:4.2} ms/entry/thread)",
                        scanned as f32 / (t - start) as f32).into_bytes());
                }
            }
        }
        let hangs = lock(&self.st).nb_hang;
        if hangs > 0 {
            s(format!("scan operation timeouts = {hangs}").into_bytes());
        }
    }

    /// RecursiveTaskTermination: the task is done with its own work; if
    /// its subdirectories are done too, it ends, and so do its parents
    /// whose last child it was. The root's end ends the scan.
    fn recursive_task_termination(&self, i: usize, ep: &EntryProcessor, task: Arc<Task>, complete: bool) {
        lock(&self.st).threads[i].last_action = now();
        let done = {
            let mut tr = lock(&task.tree);
            tr.1 = true;
            tr.0 == 0
        };
        if !done {
            self.display(LVL_FULL, &cat!(task.path, b" finished, but there are still child tasks"));
            let mut st = lock(&self.st);
            st.threads[i].busy = false;
            st.threads[i].task = None;
            st.threads[i].last_action = now();
            return;
        }
        let mut current = task;
        loop {
            self.display(LVL_FULL, &cat!(current.path, b" is finished and has no child left => merging to the parent task"));
            let parent = current.parent.clone();
            let parent_done = match &parent {
                Some(p) => {
                    let mut tr = lock(&p.tree);
                    tr.0 -= 1;
                    tr.0 == 0 && tr.1
                }
                None => {
                    // the end of the mother task: the summary
                    let (d, count, errors) = {
                        let st = lock(&self.st);
                        (st.accurate_start.elapsed(), st.threads.iter().map(|t| t.entries_handled).sum::<u32>(),
                         st.threads.iter().map(|t| t.entries_errors).sum::<u32>())
                    };
                    self.display(LVL_MAJOR, &cat!(if complete { b"Full scan".as_slice() } else { b"Scan" }, b" of ",
                        self.root_name(), format!(" {}, {count} entries found ({errors} errors). Duration = {}.{:02}s",
                            if complete { "completed" } else { "aborted" }, d.as_secs(), d.subsec_micros() / 10000)
                            .as_bytes()));
                    self.display(LVL_EVENT, b"Flushing pipeline...");
                    self.terminate_scan(ep, complete, now());
                    true
                }
            };
            {
                let mut st = lock(&self.st);
                st.threads[i].last_action = now();
            }
            self.display(LVL_FULL, &cat!(b"Freeing task ", current.path,
                format!(" fd {}", current.fd.load(Ordering::Relaxed)).as_bytes()));
            drop(current);
            match parent {
                Some(p) if parent_done => current = p,
                _ => break,
            }
        }
        let mut st = lock(&self.st);
        st.threads[i].busy = false;
            st.threads[i].task = None;
        st.threads[i].last_action = now();
    }

    /// StartScan
    fn start_scan(&self) -> i32 {
        let root = Task {
            path: self.g.fs_path.clone(), relpath: None, depth: 0, dir_id: EntryId::default(), parent_id: EntryId::default(),
            // SAFETY: a plain C struct, filled before use
            dir_md: unsafe { std::mem::zeroed() }, parent: None, partial_scan_root: self.partial_scan_root.clone(),
            fd: AtomicI32::new(-1), tree: Mutex::new((0, false)),
        };
        if let Some(p) = &self.partial_scan_root {
            if !p.starts_with(&self.g.fs_path) {
                self.display(LVL_CRIT, &cat!(b"ERROR scan root ", p, b" is not under fs root ", self.g.fs_path));
                return -1;
            }
        }
        let start = now();
        {
            let mut st = lock(&self.st);
            st.scan_start_time = start;
            st.accurate_start = Instant::now();
        }
        match Lmgr::init_access(self.lmgr_cfg, &self.log) {
            Err(_) => self.display(LVL_MAJOR, b"WARNING: won't be able to update scan stats"),
            Ok(mut lmgr) => {
                if let Ok(v) = lmgr.get_var(vars::LAST_SCAN_START_TIME) {
                    let _ = lmgr.set_var(vars::PREV_SCAN_START_TIME, &v);
                }
                if let Ok(v) = lmgr.get_var(vars::LAST_SCAN_END_TIME) {
                    let _ = lmgr.set_var(vars::PREV_SCAN_END_TIME, &v);
                }
                let ts = (start as u64).to_string();
                let _ = lmgr.set_var(vars::LAST_SCAN_START_TIME, ts.as_bytes());
                let _ = lmgr.set_var(vars::LAST_SCAN_LAST_ACTION_TIME, ts.as_bytes());
                let _ = lmgr.set_var(vars::LAST_SCAN_STATUS, vars::SCAN_STATUS_RUNNING.as_bytes());
                let _ = lmgr.set_var(vars::LAST_SCAN_NB_THREADS, (self.cfg.nb_threads_scan as i32).to_string().as_bytes());
                lock(&self.st).is_first_scan = false;
                match lamplighter_listmgr::get::entry_count(&mut lmgr) {
                    Ok(0) => {
                        lock(&self.st).is_first_scan = true;
                        self.display(LVL_EVENT, b"Notice: this is the first scan (DB is empty)");
                    }
                    Err(rc) => self.display(LVL_MAJOR, format!("Failed to retrieve entry count from DB: error {rc}").as_bytes()),
                    Ok(n) => self.display(LVL_DEBUG, format!("{n} entries in DB before starting the scan").as_bytes()),
                }
                let _ = lmgr.flush_commit();
            }
        }
        {
            // ResetScanStats, and the mother task
            let mut st = lock(&self.st);
            for th in st.threads.iter_mut() {
                *th = ThreadInfo { busy: th.busy, last_action: th.last_action, task: th.task.take(),
                                   hang_reported: th.hang_reported, ..ThreadInfo::default() };
            }
            st.running = true;
        }
        self.insert_task(Arc::new(root));
        0
    }

    /// check_entry_dev: 0, or -1 for an entry to skip
    fn check_entry_dev(&self, entry_dev: u64, path: &[u8], is_root: bool) -> i32 {
        if entry_dev == self.root_dev.load(Ordering::Relaxed) {
            return 0;
        }
        match stat(&self.g.fs_path) {
            Err(rc) => {
                self.display(LVL_CRIT, &cat!(b"stat failed on ", self.g.fs_path, b": ", strerror(-rc).as_bytes()));
                self.display(LVL_CRIT, b"ERROR accessing FileSystem: EXITING.");
                std::process::exit(rc);
            }
            Ok(root_md) => {
                let old = self.root_dev.load(Ordering::Relaxed);
                if root_md.st_dev != old {
                    self.display(LVL_MAJOR, format!("WARNING: Filesystem device id changed (old={old:X}, new={:X}): \
                        checking if it has been remounted", root_md.st_dev).as_bytes());
                    self.root_dev.store(root_md.st_dev, Ordering::Relaxed);
                }
            }
        }
        let root_dev = self.root_dev.load(Ordering::Relaxed);
        if entry_dev != root_dev {
            if is_root {
                return -1;
            }
            if setting::stay_in_fs(self.g.stay_in_fs) {
                self.display(LVL_CRIT, &cat!(path, format!(" (0x{entry_dev:08X}) is in a filesystem different from root \
                    (0x{root_dev:08X}), entry ignored").as_bytes()));
                return -1;
            }
            self.display(LVL_DEBUG, &cat!(path, format!(" (0x{entry_dev:08X}) is in a filesystem different from root \
                (0x{root_dev:08X}), but 'stay_in_fs' parameter is disabled: processing entry anyhow").as_bytes()));
        }
        0
    }

    /// ignore_entry
    fn ignore_entry(&self, schema: &lamplighter_listmgr::schema::Schema, path: &[u8], name: &[u8], depth: u32,
                    st: &libc::stat) -> bool {
        #[cfg(feature = "fid")]
        for dir in [self.fs.dot_lustre_dir(), self.fs.fid_dir()] {
            if path == dir.as_slice() {
                self.display(LVL_DEBUG, &cat!(b"Ignoring '", path, b"'"));
                return true;
            }
        }
        let mut a = AttrSet::default();
        a.mask.set_index(ATTR_INDEX_NAME);
        a.name = name.to_vec();
        a.mask.set_index(ATTR_INDEX_FULLPATH);
        a.fullpath = path.to_vec();
        a.mask.set_index(ATTR_INDEX_DEPTH);
        a.depth = depth;
        stat2attrs(st, &mut a, self.numbers, setting::last_access_only_atime(self.g.last_access_only_atime));
        // (the id is not known yet in FID builds)
        #[cfg(feature = "fid")]
        let id = EntryId::default();
        #[cfg(not(feature = "fid"))]
        let id = EntryId { fs_key: self.fs_key, inode: st.st_ino };
        let ctx = MatchCtx { log: &self.log, uid_gid_as_numbers: self.numbers, smi: None, no_warning: false,
                             fs_path: &self.g.fs_path, reg: Some(schema.reg), time_mod: None };
        let mut rc = Match::NoMatch;
        // the rules as a reload updated them (fs_scan_config, read live)
        let live = lamplighter_config::reload::ignore_rules();
        for item in live.as_deref().unwrap_or(&self.cfg.ignore) {
            match matching::entry_matches(&ctx, &id, &a, &item.expr) {
                Match::Match => return true,
                Match::MissingAttr => {
                    self.display(LVL_MAJOR, b"Attribute is missing for checking ignore rule");
                    if rc != Match::Err {
                        rc = Match::MissingAttr;
                    }
                }
                Match::Err => {
                    self.display(LVL_CRIT, b"An error occurred when checking ignore rule");
                    rc = Match::Err;
                }
                Match::NoMatch => {}
            }
        }
        rc != Match::NoMatch
    }

    /// openat_noatime (from the parent's descriptor), or open_noatime,
    /// for readdir
    fn open_dir(&self, path: &[u8], pfd: i32, relpath: Option<&[u8]>) -> Result<i32, i32> {
        let at = pfd != -1 && relpath.is_some();
        let p = cs(if at { relpath.unwrap_or_default() } else { path });
        let flags = libc::O_RDONLY | libc::O_DIRECTORY;
        let mut had_eperm = false;
        let mut fd = -1;
        // SAFETY: a valid path (and an open directory)
        let open = |f: i32| unsafe { if at { libc::openat(pfd, p.as_ptr(), f) } else { libc::open(p.as_ptr(), f) } };
        if self.noatime_permitted.load(Ordering::Relaxed) {
            fd = open(flags | libc::O_NOATIME);
            if fd < 0 && errno() == libc::EPERM {
                had_eperm = true;
            }
        }
        if fd < 0 {
            fd = open(flags);
        }
        if fd < 0 {
            return Err(-errno());
        }
        if had_eperm {
            self.display(LVL_DEBUG, if at {
                b"openat failed with O_NOATIME, but was successful without it: disabling NOATIME.".as_slice()
            } else {
                b"open failed with O_NOATIME, but was successful without it: disabling NOATIME."
            });
            self.noatime_permitted.store(false, Ordering::Relaxed);
        }
        Ok(fd)
    }

    /// path2id: a directory's id (its FID, or fs_key and inode)
    fn path2id(&self, path: &[u8], st: &libc::stat) -> Result<EntryId, i32> {
        #[cfg(feature = "fid")]
        {
            let _ = st;
            lamplighter_listmgr::lustre::path2fid(&self.log, path)
        }
        #[cfg(not(feature = "fid"))]
        {
            let _ = path;
            Ok(EntryId { fs_key: self.fs_key, inode: st.st_ino })
        }
    }

    /// openat_noatime(rddir = false): an entry, to get its FID. Without
    /// the parent's descriptor (-1: the entries of a partial scan's path)
    /// it fails, as in C, and GET_FID gets the FID by path.
    #[cfg(feature = "fid")]
    fn open_entry(&self, pfd: i32, name: &[u8]) -> i32 {
        let p = cs(name);
        let flags = libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW;
        let mut had_eperm = false;
        let mut fd = -1;
        // SAFETY: a valid path (and an open directory)
        let open = |f: i32| unsafe { libc::openat(pfd, p.as_ptr(), f) };
        if self.noatime_permitted.load(Ordering::Relaxed) {
            fd = open(flags | libc::O_NOATIME);
            if fd < 0 && errno() == libc::EPERM {
                had_eperm = true;
            }
        }
        if fd < 0 {
            fd = open(flags);
        }
        if had_eperm && fd >= 0 {
            self.display(LVL_DEBUG, b"openat failed with O_NOATIME, but was successful without it: disabling NOATIME.");
            self.noatime_permitted.store(false, Ordering::Relaxed);
        }
        fd
    }

    /// check_dir_error: a directory that cannot be read disables GC
    fn check_dir_error(&self, rc: i32) {
        if rc != 0 && rc.abs() != libc::ENOENT && rc.abs() != libc::ESTALE {
            self.nogc.store(true, Ordering::Relaxed);
            self.display(LVL_CRIT, b"Disabling GC because the namespace can't be fully scanned");
        }
    }

    /// create_child_task: a task for a subdirectory, a child of `parent`
    /// (whose id is `parent_id`), on the stack
    fn create_child_task(&self, path: Vec<u8>, st: libc::stat, parent: &Arc<Task>, parent_id: EntryId,
                         scan_root: Option<Vec<u8>>, entryname: Option<&[u8]>) -> i32 {
        let dir_id = match self.path2id(&path, &st) {
            Ok(id) => id,
            Err(rc) => return rc,
        };
        let task = Task {
            dir_id,
            dir_md: st,
            depth: parent.depth + 1,
            parent: Some(parent.clone()),
            parent_id,
            partial_scan_root: scan_root.or_else(|| parent.partial_scan_root.clone()),
            relpath: entryname.map(|n| n.to_vec()),
            path,
            fd: AtomicI32::new(-1),
            tree: Mutex::new((0, false)),
        };
        // AddChildTask, then InsertTask_to_Stack
        lock(&parent.tree).0 += 1;
        self.insert_task(Arc::new(task));
        0
    }

    /// process_one_entry: stat an entry, then a child task for a
    /// directory, or its operation for the pipeline. `parentfd` -1: by path.
    fn process_one_entry(&self, ep: &EntryProcessor, task: &Arc<Task>, dir_id: EntryId, name: &[u8], parentfd: i32) -> i32 {
        let path = cat!(task.path, b"/", name);
        if path.len() >= PATH_MAX {
            self.display(LVL_EVENT, &cat!(b"Path too long: ", task.path, b"/", name, b", skipping entry"));
            return -libc::ENAMETOOLONG;
        }
        let st = if parentfd != -1 {
            // SAFETY: an open directory and a valid name
            unsafe {
                let mut st: libc::stat = std::mem::zeroed();
                if libc::fstatat(parentfd, cs(name).as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) == -1 {
                    Err(-errno())
                } else {
                    Ok(st)
                }
            }
        } else {
            lstat(&path)
        };
        #[allow(unused_mut)]
        let mut no_md = false;
        let st = match st {
            Ok(st) => st,
            // an entry on a disconnected OST: pushed anyhow, so that its
            // information in the database is not lost
            #[cfg(feature = "lustre")]
            Err(rc) if self.is_lustre && rc == -libc::ESHUTDOWN => {
                self.display(LVL_EVENT, &cat!(b"Entry ", path, b" is on inactive OST or MDT. Cannot get its attributes."));
                no_md = true;
                // SAFETY: a plain C struct, all zeroes (no attribute is read
                // from it)
                unsafe { std::mem::zeroed() }
            }
            Err(rc) => {
                self.display(LVL_MAJOR, &cat!(b"failed to stat ", path, b" (", strerror(-rc).as_bytes(), b"): entry ignored"));
                return rc;
            }
        };
        if !no_md {
            if self.ignore_entry(ep.ctx.schema, &path, name, task.depth, &st) {
                self.display(LVL_DEBUG, &cat!(path, b" matches an 'ignore' rule. Skipped."));
                return 0;
            }
            if self.check_entry_dev(st.st_dev, &path, false) != 0 {
                return 0;
            }
            if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
                return self.create_child_task(path, st, task, dir_id, None, Some(name));
            }
        }
        let t = now() as u32;
        let mut a = AttrSet::default();
        a.mask.set_index(ATTR_INDEX_PARENT_ID);
        a.parent_id = dir_id;
        a.mask.set_index(ATTR_INDEX_NAME);
        a.name = name.to_vec();
        a.mask.set_index(ATTR_INDEX_FULLPATH);
        a.fullpath = path.clone();
        a.mask.set_index(ATTR_INDEX_INVALID);
        a.invalid = false;
        a.mask.set_index(ATTR_INDEX_DEPTH);
        a.depth = task.depth;
        if !no_md {
            stat2attrs(&st, &mut a, self.numbers, setting::last_access_only_atime(self.g.last_access_only_atime));
        }
        a.mask.set_index(ATTR_INDEX_MD_UPDATE);
        a.md_update = t;
        a.mask.set_index(ATTR_INDEX_PATH_UPDATE);
        a.path_update = t;
        #[cfg(not(feature = "fid"))]
        let (entry_id, stage) = (Some(EntryId { fs_key: self.fs_key, inode: st.st_ino }), STAGE_GET_INFO_DB);
        #[cfg(feature = "fid")]
        let (entry_id, stage) = self.entry_fid(parentfd, name);
        #[cfg(feature = "lustre")]
        {
            let is_reg = !no_md && st.st_mode & libc::S_IFMT == libc::S_IFREG;
            // the stripes now, faster than later in the pipeline (which
            // tries again if this fails); every scan, as layouts change
            // (HAVE_LLAPI_FSWAP_LAYOUTS). (C asked the parent's descriptor
            // even without one, for a partial scan's path, and failed: the
            // path is asked then.)
            if no_md || is_reg {
                let r = if parentfd != -1 {
                    lamplighter_listmgr::lustre::stripe_by_dirfd(&self.log, parentfd, name)
                } else {
                    lamplighter_listmgr::lustre::stripe_by_path(&self.log, &path)
                };
                match r {
                    Ok((info, items)) => {
                        a.mask.set_index(ATTR_INDEX_STRIPE_INFO);
                        a.mask.set_index(ATTR_INDEX_STRIPE_ITEMS);
                        a.stripe_info = info;
                        a.stripe_items = items;
                    }
                    // (not set: the pipeline gets them)
                    Err(_) => {}
                }
            }
            if self.g.lustre_projid && is_reg {
                self.get_projid(&mut a, &path, &entry_id.unwrap_or_default(), FSSCAN_TAG, b"");
            }
        }
        let op = Op { entry_id, fs_attrs: a, ..Op::default() };
        ep.push(op, stage);
        0
    }

    /// The FID of a scanned entry, from its descriptor: then the operation
    /// starts at GET_INFO_DB, else at GET_FID (which asks its path)
    #[cfg(feature = "fid")]
    fn entry_fid(&self, parentfd: i32, name: &[u8]) -> (Option<EntryId>, usize) {
        let fd = self.open_entry(parentfd, name);
        if fd < 0 {
            let e = errno();
            self.display(LVL_DEBUG, &cat!(format!("openat failed on <parent_fd={parentfd}>/").as_bytes(), name, b": ",
                strerror(e).as_bytes()));
            return (None, crate::pipeline::STAGE_GET_FID);
        }
        let out = match lamplighter_listmgr::lustre::fd2fid(&self.log, fd) {
            Ok(id) => (Some(id), STAGE_GET_INFO_DB),
            Err(rc) => {
                self.display(LVL_DEBUG, &cat!(format!("fd2fid failed on <parent_fd={parentfd}>/").as_bytes(), name,
                    b": ", strerror(-rc).as_bytes()));
                (None, crate::pipeline::STAGE_GET_FID)
            }
        };
        // SAFETY: our own descriptor
        unsafe { libc::close(fd) };
        out
    }

    /// lustre_project_get_id for a scanned entry (`what`: b"" or b"dir ")
    #[cfg(feature = "lustre")]
    fn get_projid(&self, a: &mut AttrSet, path: &[u8], id: &EntryId, _tag: &str, what: &[u8]) {
        let rc = lamplighter_listmgr::lustre::project_get_id(&self.log, path);
        if rc < 0 {
            self.display(LVL_MAJOR, &cat!(b"Failed to get lustre projid for ", what, path, format!(": error {rc}")));
        } else {
            self.display(LVL_FULL, &cat!(format!("{}: projid={rc} for ", id.to_str()).as_bytes(), path));
            a.mask.set_index(ATTR_INDEX_PROJID);
            a.projid = rc as u32;
        }
    }

    /// process_one_dir: read a directory, each entry processed
    fn process_one_dir(&self, ep: &EntryProcessor, task: &Arc<Task>, dir_id: EntryId, nb_entries: &mut u32,
                       nb_errors: &mut u32) -> i32 {
        *nb_entries = 0;
        let pfd = task.parent.as_ref().map(|p| p.fd.load(Ordering::Relaxed)).unwrap_or(-1);
        let fd = match self.open_dir(&task.path, pfd, task.relpath.as_deref()) {
            Ok(fd) => fd,
            Err(rc) => {
                self.display(LVL_CRIT, &cat!(b"open failed on ", task.path, b" (", strerror(-rc).as_bytes(), b")"));
                *nb_errors += 1;
                self.check_dir_error(rc);
                return rc;
            }
        };
        self.display(LVL_FULL, &cat!(b"Setting task ", task.path, format!(" fd {fd}").as_bytes()));
        task.fd.store(fd, Ordering::Relaxed);
        let mut buf = vec![0u8; 4096];
        let mut rc;
        loop {
            // SAFETY: an open directory and a 4096-byte buffer
            rc = unsafe { libc::syscall(libc::SYS_getdents64, fd, buf.as_mut_ptr(), buf.len()) } as i64;
            if rc <= 0 {
                break;
            }
            let mut pos = 0usize;
            while pos < rc as usize {
                let reclen = u16::from_ne_bytes([buf[pos + 16], buf[pos + 17]]) as usize;
                let name = lamplighter_config::cstr(&buf[pos + 19..pos + reclen]).to_vec();
                pos += reclen;
                // break ASAP if requested
                if self.force_stop.load(Ordering::Relaxed) {
                    self.display(LVL_EVENT, &cat!(b"Stop requested: cancelling directory scan operation (in '",
                        task.path, b"')"));
                    return -libc::ECANCELED;
                }
                if name == b"." || name == b".." {
                    continue;
                }
                *nb_entries += 1;
                if self.process_one_entry(ep, task, dir_id, &name, fd) != 0 {
                    *nb_errors += 1;
                }
            }
        }
        let mut out = 0;
        if rc < 0 {
            let e = errno();
            self.display(LVL_CRIT, &cat!(b"ERROR reading directory ", task.path, b" (", strerror(e).as_bytes(), b")"));
            *nb_errors += 1;
            out = e;
        }
        // (the descriptor is closed when the task is freed)
        out
    }

    /// push_dir_list: one task per scan_only directory
    fn push_dir_list(&self, task: &Arc<Task>, dir_id: EntryId) -> i32 {
        for dir in self.cfg.dir_list.clone() {
            if !dir.starts_with(&task.path) {
                self.display(LVL_CRIT, &cat!(b"ERROR: ", dir, b" is supposed to be under ", task.path));
                return -libc::EINVAL;
            }
            let path = cat!(task.path, b"/", next_name(&task.path, &dir));
            let st = match lstat(&path) {
                Ok(st) => st,
                Err(rc) => {
                    self.display(LVL_MAJOR, &cat!(b"Failed to stat directory '", path, b"'"));
                    return rc;
                }
            };
            self.display(LVL_FULL, &cat!(b"Pushing dir '", path, b"' to reach sub-tree '", dir, b"'"));
            let rc = self.create_child_task(path, st, task, dir_id, Some(dir), None);
            if rc != 0 {
                return rc;
            }
        }
        0
    }

    /// process_one_task
    fn process_one_task(&self, ep: &EntryProcessor, task: &Arc<Task>, nb_entries: &mut u32, nb_errors: &mut u32) -> i32 {
        let (mut dir_id, mut dir_md) = (task.dir_id, task.dir_md);
        // the root task: check that the filesystem is still mounted
        if task.parent.is_none() {
            match stat(&task.path) {
                Ok(st) => dir_md = st,
                Err(rc) => {
                    self.display(LVL_CRIT, &cat!(b"stat failed on ", task.path, b" (", strerror(-rc).as_bytes(), b")"));
                    self.display(LVL_CRIT, b"Error accessing filesystem: exiting");
                    std::process::exit(1);
                }
            }
            if self.check_entry_dev(dir_md.st_dev, &task.path, true) != 0 {
                dir_md.st_dev = self.root_dev.load(Ordering::Relaxed);
            }
            dir_id = match self.path2id(&task.path, &dir_md) {
                Ok(id) => id,
                Err(rc) => {
                    *nb_errors += 1;
                    return rc;
                }
            };
        }
        let partial = task.partial_scan_root.clone().filter(|r| task.path.len() < r.len());
        if let Some(root) = partial {
            if !root.starts_with(&task.path) {
                self.display(LVL_CRIT, &cat!(b"ERROR: ", root, b" is supposed to be under ", task.path));
                *nb_errors += 1;
                return -libc::EINVAL;
            }
            let name = next_name(&task.path, &root);
            self.display(LVL_DEBUG, &cat!(b"Partial scan: processing '", name, b"' in ", task.path));
            let rc = self.process_one_entry(ep, task, dir_id, &name, -1);
            if rc != 0 {
                *nb_errors += 1;
                return rc;
            }
        } else if task.depth == 0 && !self.cfg.dir_list.is_empty() {
            let rc = self.push_dir_list(task, dir_id);
            if rc != 0 {
                *nb_errors += 1;
                return rc;
            }
        } else {
            let rc = self.process_one_dir(ep, task, dir_id, nb_entries, nb_errors);
            if rc != 0 {
                return rc;
            }
        }
        if task.depth > 0 {
            let t = now() as u32;
            let mut a = AttrSet::default();
            a.mask.set_index(ATTR_INDEX_PARENT_ID);
            a.parent_id = task.parent_id;
            a.mask.set_index(ATTR_INDEX_NAME);
            a.name = basename(&task.path).to_vec();
            a.name.truncate(255);
            a.mask.set_index(ATTR_INDEX_FULLPATH);
            a.fullpath = task.path.clone();
            a.mask.set_index(ATTR_INDEX_INVALID);
            a.invalid = false;
            a.mask.set_index(ATTR_INDEX_DEPTH);
            a.depth = task.depth - 1;
            a.mask.set_index(ATTR_INDEX_DIRCOUNT);
            a.dircount = *nb_entries;
            stat2attrs(&dir_md, &mut a, self.numbers, setting::last_access_only_atime(self.g.last_access_only_atime));
            #[cfg(feature = "lustre")]
            if self.g.lustre_projid {
                self.get_projid(&mut a, &task.path, &dir_id, FSSCAN_TAG, b"dir ");
            }
            a.mask.set_index(ATTR_INDEX_MD_UPDATE);
            a.mask.set_index(ATTR_INDEX_PATH_UPDATE);
            a.md_update = t;
            a.path_update = t;
            ep.push(Op { entry_id: Some(dir_id), fs_attrs: a, ..Op::default() }, STAGE_GET_INFO_DB);
        }
        0
    }

    /// Robinhood_StatsScan's numbers, while the scan runs:
    /// (last action, scanned, errors, avg ms/entry, current ms/entry)
    fn stats(&self) -> (i64, u32, u32, f64, f64) {
        let st = lock(&self.st);
        let (mut last_action, mut scanned, mut errors, mut nb_done) = (0i64, 0u32, 0u32, 0u32);
        let (mut total, mut curr) = (Duration::ZERO, Duration::ZERO);
        for th in &st.threads {
            if th.busy && th.last_action > last_action {
                last_action = th.last_action;
            }
            if th.entries_handled > 0 {
                total += th.time_consumed;
                curr += th.last_processing_time;
                scanned += th.entries_handled;
                nb_done += 1;
            }
            errors += th.entries_errors;
        }
        let avg = if scanned > 0 { total.as_secs_f64() * 1000.0 / scanned as f64 } else { 0.0 };
        let cur = if nb_done > 0 { curr.as_secs_f64() * 1000.0 / nb_done as f64 } else { 0.0 };
        (last_action, scanned, errors, avg, cur)
    }

    /// FSScan_StoreStats
    pub fn store_stats(&self, lmgr: &mut Lmgr) {
        self.update_max_usage();
        let _ = lmgr.set_var(vars::LAST_SCAN_NB_THREADS, (self.cfg.nb_threads_scan as i32).to_string().as_bytes());
        let (last_action, scanned, errors, avg, cur) = self.stats();
        let hangs = lock(&self.st).nb_hang.to_string();
        if !lock(&self.st).running {
            let _ = lmgr.set_var(vars::LAST_SCAN_TIMEOUTS, hangs.as_bytes());
            return;
        }
        if last_action > 0 {
            let _ = lmgr.set_var(vars::LAST_SCAN_LAST_ACTION_TIME, (last_action as u64).to_string().as_bytes());
        }
        if scanned > 0 {
            let _ = lmgr.set_var(vars::LAST_SCAN_ENTRIES_SCANNED, scanned.to_string().as_bytes());
            let _ = lmgr.set_var(vars::LAST_SCAN_ERRORS, errors.to_string().as_bytes());
            let _ = lmgr.set_var(vars::LAST_SCAN_AVGMSPE, format!("{avg:.2}").as_bytes());
            let _ = lmgr.set_var(vars::LAST_SCAN_CURMSPE, format!("{cur:.2}").as_bytes());
        }
        let _ = lmgr.set_var(vars::LAST_SCAN_TIMEOUTS, hangs.as_bytes());
    }

    /// TerminateScan
    fn terminate_scan(&self, ep: &EntryProcessor, complete: bool, end: i64) {
        match Lmgr::init_access(self.lmgr_cfg, &self.log) {
            Err(_) => self.display(LVL_MAJOR, b"WARNING: won't be able to update scan stats"),
            Ok(mut lmgr) => {
                let _ = lmgr.set_var(vars::LAST_SCAN_END_TIME, (end as u64).to_string().as_bytes());
                self.store_stats(&mut lmgr);
                let status = match &self.partial_scan_root {
                    Some(r) => cat!(vars::SCAN_STATUS_PARTIAL.as_bytes(), b" (", r, b")"),
                    None => if complete { vars::SCAN_STATUS_DONE } else { vars::SCAN_STATUS_INCOMPLETE }.as_bytes().to_vec(),
                };
                let _ = lmgr.set_var(vars::LAST_SCAN_STATUS, &status);
                let _ = lmgr.flush_commit();
            }
        }
        if complete {
            let mut gc = GcOp { gc_entries: false, gc_names: false, attrs: AttrSet::default(), what: "Remove obsolete entries" };
            let (is_first_scan, scan_start_time) = {
                let st = lock(&self.st);
                (st.is_first_scan, st.scan_start_time)
            };
            if self.nogc.load(Ordering::Relaxed) || (is_first_scan && self.partial_scan_root.is_none()) {
                gc.what = "End of flush";
            } else {
                gc.gc_names = true;
                gc.gc_entries = !(self.partial_scan_root.is_some() && ep.ctx.pols.manage_deleted);
                gc.attrs.mask.set_index(ATTR_INDEX_MD_UPDATE);
                gc.attrs.md_update = scan_start_time as u32;
            }
            if let Some(r) = &self.partial_scan_root {
                gc.attrs.mask.set_index(ATTR_INDEX_FULLPATH);
                gc.attrs.fullpath = r.clone();
            }
            // the special operation, after every other: wait for its callback
            ep.push_special_and_wait(Op { gc: Some(gc), ..Op::default() }, STAGE_RM_OLD_ENTRIES);
        }
        {
            // ResetScanStats; the last scan's status; no scan running
            let mut st = lock(&self.st);
            for th in st.threads.iter_mut() {
                *th = ThreadInfo { busy: th.busy, last_action: th.last_action, task: th.task.take(),
                                   hang_reported: th.hang_reported, ..ThreadInfo::default() };
            }
            st.last_scan_complete = complete;
            st.last_scan_time = end;
            st.last_duration = end - st.scan_start_time;
            st.scan_start_time = 0;
            st.running = false;
        }
        self.display(LVL_EVENT, &cat!(b"File list of ", self.root_name(), b" has been updated"));
        self.display(LVL_VERB, b"Sending batched alerts, if any");
        if complete {
            if let (Some(cmd), Some(reg)) = (&self.cfg.completion_command, self.reg) {
                self.run_completion_command(cmd, reg);
            }
        }
        // fsscan_once
        self.signal_scan_finished();
    }

    /// TerminateScan: the scan completion command, with only the global
    /// standard parameters (no entry attributes, nor action parameters,
    /// nor additional parameters), its error lines logged at EVENT level
    fn run_completion_command(&self, cmd: &[Vec<u8>], reg: &lamplighter_config::smi::Registry) {
        use lamplighter_tools::exec;
        let descr = format!("scan completion command '{}'", String::from_utf8_lossy(&cmd[0]));
        let ctx = exec::SubstCtx { log: &self.log, reg, id: None, attrs: None, addl: &[], fsname: &self.fsname,
                                   fs_path: &self.g.fs_path, cfg_path: &self.cfg_path, user: None,
                                   smi: None };
        match exec::subst_shell_params(&ctx, cmd, &descr) {
            Err(_) => self.display(LVL_MAJOR, &cat!(b"Invalid scan completion command: ", cmd.join(&b' '))),
            Ok(c) => {
                self.display(LVL_MAJOR, &cat!(b"Executing scan completion command: ", c.join(&b' ')));
                exec::execute_shell_command_cb(&self.log, &c, &mut |stream, line| {
                    exec::cb_stderr_to_log(&self.log, LVL_EVENT, stream, line)
                });
            }
        }
    }
}

/// strftime("%Y/%m/%d %T", localtime_r(t))
pub(crate) fn strftime(t: i64) -> Vec<u8> {
    let t = t as libc::time_t;
    // SAFETY: localtime_r and strftime with valid buffers
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        let mut buf = [0u8; 256];
        let n = libc::strftime(buf.as_mut_ptr() as *mut libc::c_char, buf.len(), b"%Y/%m/%d %T\0".as_ptr() as *const libc::c_char, &tm);
        buf[..n].to_vec()
    }
}
