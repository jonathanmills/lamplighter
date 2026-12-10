// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/robinhood/rbh_daemon.c (the signal
// handler and statistics threads, dump_stats) and src/common/rbh_misc.c
// (rh_sleep) (Copyright (C) CEA/DAM, CeCILL-C).

//! The daemon's own threads, as in C: the signal handler thread (SIGTERM
//! and SIGINT stop the scan and the pipeline cleanly, SIGUSR1 dumps the
//! statistics, SIGHUP asks for a configuration reload) and, in one-shot
//! mode, the statistics thread (a dump every `stats_interval`; in daemon
//! mode the main thread does it). Both are detached, as C's are: the
//! process ends without them. The changelog readers hand themselves back
//! here when they end (cl_reader_wait), so that whichever thread ends the
//! reading (the main thread, or the signal handler on a termination) can
//! acknowledge the last records (cl_reader_done).

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use lamplighter_engine::policy::PolicyInfo;

use lamplighter_config::logs::{self, LogState, LVL_CRIT, LVL_EVENT, LVL_MAJOR, LVL_VERB};
use lamplighter_config::modules::LmgrConfig;
use lamplighter_config::reload::{self, Current};
use lamplighter_engine::entryproc::EntryProcessor;
use lamplighter_engine::scan::Scanner;
use lamplighter_listmgr::lmgr::{Lmgr, CANCEL_RETRY};

const MAIN_TAG: &str = "Main";
const SIGHDL_TAG: &str = "SigHdlr";
const RELOAD_TAG: &str = "ReloadConfig";

pub const MODULE_MASK_FS_SCAN: i32 = 0x01;
pub const MODULE_MASK_ENTRY_PROCESSOR: i32 = 0x02;
pub const MODULE_MASK_EVENT_HDLR: i32 = 0x04;
pub const MODULE_MASK_POLICY_RUN: i32 = 0x08;

/// terminate_sig, reload_sig, dump_sig (set by the signal handlers)
static TERMINATE_SIG: AtomicI32 = AtomicI32::new(0);
static RELOAD_SIG: AtomicBool = AtomicBool::new(false);
static DUMP_SIG: AtomicBool = AtomicBool::new(false);

/// shutdown_mtx: held while stats are dumped, and by the shutdown
static SHUTDOWN: Mutex<()> = Mutex::new(());

/// What the daemon's threads work on
pub struct Daemon {
    pub log: LogState,
    pub lmgr_cfg: &'static LmgrConfig,
    pub config_path: Vec<u8>,
    pub stats_interval: i64,
    /// boot_time_str
    pub boot_time: String,
    /// running_mask
    pub running_mask: AtomicI32,
    pub scanner: OnceLock<&'static Scanner<'static>>,
    pub entryproc: OnceLock<&'static EntryProcessor<'static>>,
    /// the changelog readers (reader_info), and the filesystem's name
    #[cfg(feature = "changelogs")]
    pub readers: OnceLock<Vec<std::sync::Arc<lamplighter_engine::chglog::Reader>>>,
    #[cfg(feature = "changelogs")]
    pub fsname: Vec<u8>,
    /// the readers that ended (and how many were started)
    #[cfg(feature = "changelogs")]
    pub cl_ended: Mutex<(usize, Vec<lamplighter_engine::chglog::ReaderThread>)>,
    #[cfg(feature = "changelogs")]
    pub cl_cv: std::sync::Condvar,
    /// the module globals a configuration reload updates
    pub cur: Mutex<Current>,
    /// the modules loaded (parsing_mask)
    pub wanted: &'static [&'static str],
    /// the policy runs started (policy_run), by their index in the runs
    pub policy_runs: Mutex<Vec<(usize, Arc<PolicyInfo>)>>,
    /// policy_run_mask: the runs that are running
    pub policy_run_mask: AtomicU64,
}

extern "C" fn terminate_handler(sig: libc::c_int) {
    TERMINATE_SIG.store(sig, Ordering::SeqCst);
    CANCEL_RETRY.store(true, Ordering::SeqCst);
}

extern "C" fn reload_handler(_: libc::c_int) {
    RELOAD_SIG.store(true, Ordering::SeqCst);
}

extern "C" fn usr_handler(_: libc::c_int) {
    DUMP_SIG.store(true, Ordering::SeqCst);
}

/// The signal a termination was asked by (terminate_sig), or 0
pub fn terminate_sig() -> i32 {
    TERMINATE_SIG.load(Ordering::SeqCst)
}

/// pthread_mutex_lock(&shutdown_mtx): the main thread waits there for a
/// shutdown in progress (which ends the process)
pub fn wait_shutdown() {
    let _g = SHUTDOWN.lock();
    loop {
        std::thread::park();
    }
}

/// rh_sleep (lamplighter_engine::rh_sleep)
pub fn rh_sleep(seconds: u32) {
    lamplighter_engine::rh_sleep(seconds as i64)
}

impl Daemon {
    fn display(&self, level: i32, tag: &str, msg: &[u8]) {
        logs::display(&self.log, level, tag, msg);
    }

    /// The policy runs started so far
    pub fn set_policy_runs(&self, runs: &[(usize, Arc<PolicyInfo>)]) {
        *self.policy_runs.lock().unwrap_or_else(|e| e.into_inner()) = runs.to_vec();
    }

    /// The policy runs that are running (in policy_run_mask)
    fn running_policies(&self) -> Vec<Arc<PolicyInfo>> {
        let mask = self.policy_run_mask.load(Ordering::SeqCst);
        self.policy_runs.lock().unwrap_or_else(|e| e.into_inner()).iter()
            .filter(|(k, _)| mask & (1 << k) != 0).map(|(_, p)| p.clone()).collect()
    }

    /// running_mask2str
    pub fn running_mask2str(&self) -> String {
        let mask = self.running_mask.load(Ordering::SeqCst);
        let mut s = String::new();
        if mask & MODULE_MASK_FS_SCAN != 0 {
            s.push_str("scan,");
        }
        if mask & MODULE_MASK_EVENT_HDLR != 0 {
            s.push_str("log_reader,");
        }
        if mask & MODULE_MASK_POLICY_RUN != 0 {
            let names: Vec<String> = self.running_policies().iter()
                .map(|p| String::from_utf8_lossy(&p.descr.name).into_owned()).collect();
            s.push_str(&format!("policy_run({}),", names.join(",")));
        }
        // (the final comma is removed)
        s.pop();
        s
    }

    /// dump_stats
    fn dump_stats(&self, lmgr: &mut Lmgr) {
        // the daemon is shutting down: no dump
        let Ok(_g) = SHUTDOWN.try_lock() else { return };
        let s = |msg: String| logs::display(&self.log, LVL_MAJOR, "STATS", msg.as_bytes());
        let now = String::from_utf8_lossy(&strftime(lamplighter_engine::now())).into_owned();
        s(format!("==================== Dumping stats at {now} ====================="));
        s("======== General statistics =========".into());
        s(format!("Daemon start time: {}", self.boot_time));
        s(format!("Started modules: {}", self.running_mask2str()));
        let mask = self.running_mask.load(Ordering::SeqCst);
        if mask & MODULE_MASK_FS_SCAN != 0 {
            if let Some(sc) = self.scanner.get() {
                sc.dump_stats();
                sc.store_stats(lmgr);
            }
        }
        #[cfg(feature = "changelogs")]
        if mask & MODULE_MASK_EVENT_HDLR != 0 {
            if let Some(r) = self.readers.get() {
                lamplighter_engine::chglog::dump_stats(&self.log, r, &self.fsname);
                lamplighter_engine::chglog::store_stats(lmgr, r);
            }
        }
        if mask & MODULE_MASK_ENTRY_PROCESSOR != 0 {
            if let Some(ep) = self.entryproc.get() {
                ep.dump_current_stages();
            }
        }
        if mask & MODULE_MASK_POLICY_RUN != 0 {
            for p in self.running_policies() {
                p.dump_stats();
            }
        }
    }

    /// stats_thr, in its own thread (one-shot mode)
    pub fn start_stats_thread(&'static self) {
        std::thread::spawn(move || self.stats_thr());
    }

    /// stats_thr: a statistics dump every `stats_interval`, until a
    /// termination (in daemon mode, the main thread ends there)
    pub fn stats_thr(&self) {
        let Ok(mut lmgr) = Lmgr::init_access(self.lmgr_cfg, &self.log) else { return };
        self.display(LVL_VERB, MAIN_TAG, b"Statistics thread started");
        // (log_config.stats_interval: a reload changes it)
        let wait = || {
            let interval = reload::setting::stats_interval(self.stats_interval);
            rh_sleep(if interval > 0 { interval as u32 } else { 1 })
        };
        wait();
        while terminate_sig() == 0 {
            self.dump_stats(&mut lmgr);
            wait();
        }
    }

    /// A reader thread ended
    #[cfg(feature = "changelogs")]
    pub fn reader_ended(&self, t: lamplighter_engine::chglog::ReaderThread) {
        lock(&self.cl_ended).1.push(t);
        self.cl_cv.notify_all();
    }

    /// cl_reader_wait: until every reader started has ended
    #[cfg(feature = "changelogs")]
    pub fn cl_reader_wait(&self) {
        let mut g = lock(&self.cl_ended);
        while g.1.len() < g.0 {
            g = self.cl_cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// cl_reader_done: acknowledge the records still batched for clearing,
    /// close the changelogs, dump and store the readers' statistics (once:
    /// the readers are taken)
    #[cfg(feature = "changelogs")]
    pub fn cl_reader_done(&self) {
        use lamplighter_engine::chglog;
        let mut ended = std::mem::take(&mut lock(&self.cl_ended).1);
        if ended.is_empty() {
            return;
        }
        for t in ended.iter_mut() {
            t.done();
        }
        let Some(readers) = self.readers.get() else { return };
        chglog::dump_stats(&self.log, readers, &self.fsname);
        if let Ok(mut l) = Lmgr::init_access(self.lmgr_cfg, &self.log) {
            chglog::store_stats(&mut l, readers);
        }
    }

    /// signal_handler_thr
    pub fn start_signal_thread(&'static self) {
        std::thread::spawn(move || self.signal_handler_thr());
        self.display(LVL_VERB, MAIN_TAG, b"Signal handler thread started successfully");
    }

    fn signal_handler_thr(&'static self) {
        let set = |sigs: &[i32], handler: extern "C" fn(libc::c_int), what: &str, ok: &str| {
            for &sig in sigs {
                // SAFETY: a handler that only stores to atomics
                let rc = unsafe {
                    let mut act: libc::sigaction = std::mem::zeroed();
                    act.sa_sigaction = handler as usize;
                    act.sa_flags = 0;
                    libc::sigaction(sig, &act, std::ptr::null_mut())
                };
                if rc == -1 {
                    self.display(LVL_CRIT, SIGHDL_TAG, format!("Error while setting signal handlers for {what}: {}",
                        std::io::Error::last_os_error()).as_bytes());
                    std::process::exit(1);
                }
            }
            self.display(LVL_VERB, SIGHDL_TAG, ok.as_bytes());
        };
        set(&[libc::SIGTERM, libc::SIGINT], terminate_handler, "SIGTERM and SIGINT",
            "Signals SIGTERM and SIGINT (daemon shutdown) are ready to be used");
        set(&[libc::SIGHUP], reload_handler, "SIGHUP", "Signal SIGHUP (config reloading) is ready to be used");
        set(&[libc::SIGUSR1], usr_handler, "SIGUSR1", "Signal SIGUSR1 (stats dump) is ready to be used");

        let mut lmgr: Option<Lmgr> = None;
        loop {
            // check for signals every second
            rh_sleep(1);
            let sig = terminate_sig();
            if sig != 0 {
                if sig == libc::SIGTERM {
                    self.display(LVL_MAJOR, SIGHDL_TAG, b"SIGTERM received: performing clean daemon shutdown");
                } else if sig == libc::SIGINT {
                    self.display(LVL_MAJOR, SIGHDL_TAG, b"SIGINT received: performing clean daemon shutdown");
                }
                // wait up to 1s for the termination mutex (no stats dump
                // while terminating)
                let start = std::time::Instant::now();
                let guard = loop {
                    if let Ok(g) = SHUTDOWN.try_lock() {
                        break Some(g);
                    }
                    if start.elapsed() >= std::time::Duration::from_secs(1) {
                        break None;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                };
                if guard.is_none() {
                    self.display(LVL_MAJOR, SIGHDL_TAG, format!("WARNING: Failed to get termination mutex: {}",
                        std::io::Error::from_raw_os_error(libc::ETIMEDOUT)).as_bytes());
                }
                // first ask the policy runs to stop submitting actions
                if self.running_mask.load(Ordering::SeqCst) & MODULE_MASK_POLICY_RUN != 0 {
                    for p in self.running_policies() {
                        p.stop();
                    }
                    logs::flush_all();
                }
                // stop feeding with changelogs (cl_reader_terminate: the
                // readers stop at their next record or poll, and are
                // waited for)
                #[cfg(feature = "changelogs")]
                if self.running_mask.load(Ordering::SeqCst) & MODULE_MASK_EVENT_HDLR != 0 {
                    if let Some(r) = self.readers.get() {
                        for r in r {
                            r.force_stop.store(true, Ordering::SeqCst);
                        }
                        self.display(LVL_EVENT, "ChangeLog", b"Stop request has been sent to all ChangeLog reader \
                            threads");
                        self.cl_reader_wait();
                    }
                    logs::flush_all();
                }
                // stop feeding from the scan
                if self.running_mask.fetch_and(!MODULE_MASK_FS_SCAN, Ordering::SeqCst) & MODULE_MASK_FS_SCAN != 0 {
                    if let Some(sc) = self.scanner.get() {
                        sc.stop();
                    }
                }
                // the entry processor can be stopped: drop the waiting
                // operations
                if self.running_mask.fetch_and(!MODULE_MASK_ENTRY_PROCESSOR, Ordering::SeqCst)
                    & MODULE_MASK_ENTRY_PROCESSOR != 0 {
                    if let Some(ep) = self.entryproc.get() {
                        ep.terminate(false);
                    }
                    // acknowledge the last changelog records
                    #[cfg(feature = "changelogs")]
                    if self.running_mask.load(Ordering::SeqCst) & MODULE_MASK_EVENT_HDLR != 0 {
                        self.cl_reader_done();
                    }
                    logs::flush_all();
                }
                // wait for the policy runs
                if self.running_mask.fetch_and(!MODULE_MASK_POLICY_RUN, Ordering::SeqCst) & MODULE_MASK_POLICY_RUN
                    != 0 {
                    for p in self.running_policies() {
                        p.wait();
                    }
                    self.policy_run_mask.store(0, Ordering::SeqCst);
                    logs::flush_all();
                }
                drop(lmgr.take());
                self.display(LVL_MAJOR, SIGHDL_TAG, b"Exiting.");
                // the process terminated because of a signal
                std::process::exit(128 + sig);
            } else if RELOAD_SIG.load(Ordering::SeqCst) {
                self.display(LVL_MAJOR, SIGHDL_TAG, b"SIGHUP received: reloading configuration");
                self.display(LVL_EVENT, RELOAD_TAG, &lamplighter_config::cat!(b"Reloading configuration from '",
                    self.config_path, b"'"));
                let rc = {
                    let mut cur = self.cur.lock().unwrap_or_else(|e| e.into_inner());
                    let rc = reload::reload(&self.config_path, self.wanted, &mut cur, &self.log);
                    // the threads read the new values from now on
                    if let Some(l) = reload::live() {
                        l.apply(&cur);
                    }
                    // the running policies wait for the GCD of their
                    // triggers' new check intervals. C left this undone
                    // (a FIXME in policy_run_cfg_reload): a reloaded
                    // interval shorter than the old GCD was checked only
                    // every old GCD (doc/RUST-PLAN.md)
                    for p in self.running_policies() {
                        lamplighter_engine::policy::update_check_interval(&p);
                    }
                    rc
                };
                if rc != 0 {
                    self.display(LVL_MAJOR, RELOAD_TAG, &lamplighter_config::cat!(
                        b"Failure reloading configuration from '", self.config_path, b"'"));
                }
                RELOAD_SIG.store(false, Ordering::SeqCst);
            } else if DUMP_SIG.load(Ordering::SeqCst) {
                self.display(LVL_MAJOR, SIGHDL_TAG, b"SIGUSR1 received: dumping stats");
                if lmgr.is_none() {
                    match Lmgr::init_access(self.lmgr_cfg, &self.log) {
                        Ok(l) => lmgr = Some(l),
                        Err(_) => return,
                    }
                }
                if let Some(l) = lmgr.as_mut() {
                    self.dump_stats(l);
                }
                DUMP_SIG.store(false, Ordering::SeqCst);
            }
        }
    }
}

#[cfg(feature = "changelogs")]
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// strftime("%Y/%m/%d %T", localtime_r(t))
pub fn strftime(t: i64) -> Vec<u8> {
    let t = t as libc::time_t;
    // SAFETY: localtime_r and strftime with valid buffers
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        let mut buf = [0u8; 256];
        let n = libc::strftime(buf.as_mut_ptr() as *mut libc::c_char, buf.len(),
            b"%Y/%m/%d %T\0".as_ptr() as *const libc::c_char, &tm);
        buf[..n].to_vec()
    }
}
