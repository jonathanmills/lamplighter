// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/fs_scan/fs_scan.c and fs_scan_main.c
// (Copyright (C) CEA/DAM, CeCILL-C).

//! The filesystem scan (FS_Scan), one thread: the walk from the root (or
//! down to a partial scan's root, or the scan_only directories), each
//! entry pushed to the pipeline, the scan variables, and the end of the
//! scan: the removal of what was not seen (RM_OLD_ENTRIES).

use std::ffi::CString;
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

/// A directory to read (robinhood_task_t)
struct Task {
    path: Vec<u8>,
    depth: u32,
    dir_id: EntryId,
    dir_md: libc::stat,
    parent_id: Option<EntryId>,
    is_root: bool,
    partial_scan_root: Option<Vec<u8>>,
}

/// The scan's state (fs_scan.c's globals, one thread)
pub struct Scanner<'a> {
    pub log: LogState,
    pub g: &'a GlobalConfig,
    pub cfg: &'a FsScanConfig,
    pub lmgr_cfg: &'a LmgrConfig,
    pub fs_key: u64,
    /// fsdev
    pub root_dev: u64,
    pub numbers: bool,
    pub partial_scan_root: Option<Vec<u8>>,
    pub nogc: bool,
    /// for the completion command's placeholders: the status managers,
    /// the filesystem name and the configuration file
    pub reg: Option<&'a lamplighter_config::smi::Registry>,
    pub fsname: Vec<u8>,
    pub cfg_path: Vec<u8>,
    is_first_scan: bool,
    scan_start_time: i64,
    accurate_start: Instant,
    entries_handled: u32,
    entries_errors: u32,
    time_consumed: Duration,
    last_processing_time: Duration,
    last_action: i64,
    usage_max: f64,
    scan_interval: i64,
    noatime_permitted: bool,
    stack: Vec<Task>,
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
        Scanner {
            log, g, cfg, lmgr_cfg, fs_key, root_dev, numbers: g.uid_gid_as_numbers, partial_scan_root, nogc,
            reg: None, fsname: Vec::new(), cfg_path: Vec::new(), is_first_scan: false, scan_start_time: 0, accurate_start: Instant::now(), entries_handled: 0,
            entries_errors: 0, time_consumed: Duration::ZERO, last_processing_time: Duration::ZERO, last_action: 0,
            usage_max: 50.0, scan_interval: 0, noatime_permitted: true, stack: Vec::new(),
        }
    }

    fn display(&self, level: i32, msg: &[u8]) {
        logs::display(&self.log, level, FSSCAN_TAG, msg);
    }

    fn root_name(&self) -> Vec<u8> {
        self.partial_scan_root.clone().unwrap_or_else(|| self.g.fs_path.clone())
    }

    /// UpdateMaxUsage: the adaptive scan interval, recorded in VARS
    fn update_max_usage(&mut self) {
        let Ok(mut lmgr) = Lmgr::init_access(self.lmgr_cfg, &self.log) else {
            self.display(LVL_MAJOR, b"WARNING: can't update usage stats");
            return;
        };
        if let Ok(v) = lmgr.get_var(vars::USAGE_MAX) {
            if let Ok(f) = String::from_utf8_lossy(&v).trim().parse::<f64>() {
                self.usage_max = f;
            }
        }
        let (min, max) = (self.cfg.min_scan_interval as f64, self.cfg.max_scan_interval as f64);
        self.scan_interval = (min + (100.0 - self.usage_max) * 0.01 * (max - min)) as i64;
        let _ = lmgr.set_var(vars::SCAN_INTERVAL, (self.scan_interval as u64).to_string().as_bytes());
        let _ = lmgr.flush_commit();
    }

    /// Robinhood_CheckScanDeadlines, once (--once), then the whole scan.
    /// Returns an error code if the scan could not start.
    pub fn run(&mut self, ep: &EntryProcessor) -> i32 {
        self.update_max_usage();
        // a first check: the last scan is not complete, and long ago
        self.display(LVL_MAJOR, &cat!(b"Starting scan of ", self.root_name()));
        let rc = self.start_scan();
        if rc != 0 {
            self.display(LVL_CRIT, &cat!(b"Error in StartScan on ", self.g.fs_path));
            return rc;
        }
        let mut last_rc = 0;
        while let Some(task) = self.stack.pop() {
            self.last_action = now();
            let (mut nb_entries, mut nb_errors) = (0u32, 0u32);
            let t = Instant::now();
            last_rc = self.process_one_task(ep, &task, &mut nb_entries, &mut nb_errors);
            let diff = t.elapsed();
            self.time_consumed += diff;
            self.entries_handled += nb_entries;
            self.entries_errors += nb_errors;
            if nb_entries > 0 {
                self.last_processing_time = diff / nb_entries;
            }
            self.last_action = now();
        }
        // RecursiveTaskTermination, for the mother task
        let d = self.accurate_start.elapsed();
        let complete = last_rc == 0;
        self.display(LVL_MAJOR, &cat!(if complete { b"Full scan".as_slice() } else { b"Scan" }, b" of ", self.root_name(),
            format!(" {}, {} entries found ({} errors). Duration = {}.{:02}s", if complete { "completed" } else { "aborted" },
                self.entries_handled, self.entries_errors, d.as_secs(), d.subsec_micros() / 10000).as_bytes()));
        self.display(LVL_EVENT, b"Flushing pipeline...");
        self.terminate_scan(ep, complete, now());
        0
    }

    /// StartScan
    fn start_scan(&mut self) -> i32 {
        let root = Task {
            path: self.g.fs_path.clone(), depth: 0, dir_id: EntryId::default(),
            // SAFETY: a plain C struct, filled before use
            dir_md: unsafe { std::mem::zeroed() }, parent_id: None, is_root: true,
            partial_scan_root: self.partial_scan_root.clone(),
        };
        if let Some(p) = &self.partial_scan_root {
            if !p.starts_with(&self.g.fs_path) {
                self.display(LVL_CRIT, &cat!(b"ERROR scan root ", p, b" is not under fs root ", self.g.fs_path));
                return -1;
            }
        }
        self.scan_start_time = now();
        self.accurate_start = Instant::now();
        match Lmgr::init_access(self.lmgr_cfg, &self.log) {
            Err(_) => self.display(LVL_MAJOR, b"WARNING: won't be able to update scan stats"),
            Ok(mut lmgr) => {
                if let Ok(v) = lmgr.get_var(vars::LAST_SCAN_START_TIME) {
                    let _ = lmgr.set_var(vars::PREV_SCAN_START_TIME, &v);
                }
                if let Ok(v) = lmgr.get_var(vars::LAST_SCAN_END_TIME) {
                    let _ = lmgr.set_var(vars::PREV_SCAN_END_TIME, &v);
                }
                let ts = (self.scan_start_time as u64).to_string();
                let _ = lmgr.set_var(vars::LAST_SCAN_START_TIME, ts.as_bytes());
                let _ = lmgr.set_var(vars::LAST_SCAN_LAST_ACTION_TIME, ts.as_bytes());
                let _ = lmgr.set_var(vars::LAST_SCAN_STATUS, vars::SCAN_STATUS_RUNNING.as_bytes());
                let _ = lmgr.set_var(vars::LAST_SCAN_NB_THREADS, (self.cfg.nb_threads_scan as i32).to_string().as_bytes());
                self.is_first_scan = false;
                match lamplighter_listmgr::get::entry_count(&mut lmgr) {
                    Ok(0) => {
                        self.is_first_scan = true;
                        self.display(LVL_EVENT, b"Notice: this is the first scan (DB is empty)");
                    }
                    Err(rc) => self.display(LVL_MAJOR, format!("Failed to retrieve entry count from DB: error {rc}").as_bytes()),
                    Ok(n) => self.display(LVL_DEBUG, format!("{n} entries in DB before starting the scan").as_bytes()),
                }
                let _ = lmgr.flush_commit();
            }
        }
        self.entries_handled = 0;
        self.entries_errors = 0;
        self.time_consumed = Duration::ZERO;
        self.last_processing_time = Duration::ZERO;
        self.stack.push(root);
        0
    }

    /// check_entry_dev: 0, or -1 for an entry to skip
    fn check_entry_dev(&mut self, entry_dev: u64, path: &[u8], is_root: bool) -> i32 {
        if entry_dev == self.root_dev {
            return 0;
        }
        match stat(&self.g.fs_path) {
            Err(rc) => {
                self.display(LVL_CRIT, &cat!(b"stat failed on ", self.g.fs_path, b": ", strerror(-rc).as_bytes()));
                self.display(LVL_CRIT, b"ERROR accessing FileSystem: EXITING.");
                std::process::exit(rc);
            }
            Ok(root_md) => {
                if root_md.st_dev != self.root_dev {
                    self.display(LVL_MAJOR, format!("WARNING: Filesystem device id changed (old={:X}, new={:X}): \
                        checking if it has been remounted", self.root_dev, root_md.st_dev).as_bytes());
                    self.root_dev = root_md.st_dev;
                }
            }
        }
        if entry_dev != self.root_dev {
            if is_root {
                return -1;
            }
            if self.g.stay_in_fs {
                self.display(LVL_CRIT, &cat!(path, format!(" (0x{entry_dev:08X}) is in a filesystem different from root \
                    (0x{:08X}), entry ignored", self.root_dev).as_bytes()));
                return -1;
            }
            self.display(LVL_DEBUG, &cat!(path, format!(" (0x{entry_dev:08X}) is in a filesystem different from root \
                (0x{:08X}), but 'stay_in_fs' parameter is disabled: processing entry anyhow", self.root_dev).as_bytes()));
        }
        0
    }

    /// ignore_entry
    fn ignore_entry(&self, schema: &lamplighter_listmgr::schema::Schema, path: &[u8], name: &[u8], depth: u32,
                    st: &libc::stat) -> bool {
        let mut a = AttrSet::default();
        a.mask.set_index(ATTR_INDEX_NAME);
        a.name = name.to_vec();
        a.mask.set_index(ATTR_INDEX_FULLPATH);
        a.fullpath = path.to_vec();
        a.mask.set_index(ATTR_INDEX_DEPTH);
        a.depth = depth;
        stat2attrs(st, &mut a, self.numbers, self.g.last_access_only_atime);
        let id = EntryId { fs_key: self.fs_key, inode: st.st_ino };
        let ctx = MatchCtx { log: &self.log, uid_gid_as_numbers: self.numbers, smi: None, no_warning: false,
                             fs_path: &self.g.fs_path, reg: Some(schema.reg) };
        let mut rc = Match::NoMatch;
        for item in &self.cfg.ignore {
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

    /// open_noatime / openat_noatime, for readdir
    fn open_dir(&mut self, path: &[u8]) -> Result<i32, i32> {
        let p = cs(path);
        let flags = libc::O_RDONLY | libc::O_DIRECTORY;
        let mut had_eperm = false;
        let mut fd = -1;
        // SAFETY: a valid path
        unsafe {
            if self.noatime_permitted {
                fd = libc::open(p.as_ptr(), flags | libc::O_NOATIME);
                if fd < 0 && errno() == libc::EPERM {
                    had_eperm = true;
                }
            }
            if fd < 0 {
                fd = libc::open(p.as_ptr(), flags);
            }
        }
        if fd < 0 {
            return Err(-errno());
        }
        if had_eperm {
            self.display(LVL_DEBUG, b"open failed with O_NOATIME, but was successful without it: disabling NOATIME.");
            self.noatime_permitted = false;
        }
        Ok(fd)
    }

    /// check_dir_error: a directory that cannot be read disables GC
    fn check_dir_error(&mut self, rc: i32) {
        if rc != 0 && rc.abs() != libc::ENOENT && rc.abs() != libc::ESTALE {
            self.nogc = true;
            self.display(LVL_CRIT, b"Disabling GC because the namespace can't be fully scanned");
        }
    }

    /// create_child_task
    fn create_child_task(&mut self, path: Vec<u8>, st: libc::stat, parent: &Task, scan_root: Option<Vec<u8>>) {
        let task = Task {
            dir_id: EntryId { fs_key: self.fs_key, inode: st.st_ino },
            dir_md: st,
            depth: parent.depth + 1,
            parent_id: Some(parent.dir_id),
            is_root: false,
            partial_scan_root: scan_root.or_else(|| parent.partial_scan_root.clone()),
            path,
        };
        self.stack.push(task);
    }

    /// process_one_entry: stat an entry, then a child task for a
    /// directory, or its operation for the pipeline. `parentfd` -1: by path.
    fn process_one_entry(&mut self, ep: &EntryProcessor, task: &Task, name: &[u8], parentfd: i32) -> i32 {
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
        let st = match st {
            Ok(st) => st,
            Err(rc) => {
                self.display(LVL_MAJOR, &cat!(b"failed to stat ", path, b" (", strerror(-rc).as_bytes(), b"): entry ignored"));
                return rc;
            }
        };
        if self.ignore_entry(ep.ctx.schema, &path, name, task.depth, &st) {
            self.display(LVL_DEBUG, &cat!(path, b" matches an 'ignore' rule. Skipped."));
            return 0;
        }
        if self.check_entry_dev(st.st_dev, &path, false) != 0 {
            return 0;
        }
        if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
            self.create_child_task(path, st, task, None);
            return 0;
        }
        let t = now() as u32;
        let mut a = AttrSet::default();
        a.mask.set_index(ATTR_INDEX_PARENT_ID);
        a.parent_id = task.dir_id;
        a.mask.set_index(ATTR_INDEX_NAME);
        a.name = name.to_vec();
        a.mask.set_index(ATTR_INDEX_FULLPATH);
        a.fullpath = path;
        a.mask.set_index(ATTR_INDEX_INVALID);
        a.invalid = false;
        a.mask.set_index(ATTR_INDEX_DEPTH);
        a.depth = task.depth;
        stat2attrs(&st, &mut a, self.numbers, self.g.last_access_only_atime);
        a.mask.set_index(ATTR_INDEX_MD_UPDATE);
        a.md_update = t;
        a.mask.set_index(ATTR_INDEX_PATH_UPDATE);
        a.path_update = t;
        let op = Op { entry_id: Some(EntryId { fs_key: self.fs_key, inode: st.st_ino }), fs_attrs: a,
                      ..Op::default() };
        ep.push(op, STAGE_GET_INFO_DB);
        0
    }

    /// process_one_dir: read a directory, each entry processed
    fn process_one_dir(&mut self, ep: &EntryProcessor, task: &Task, nb_entries: &mut u32, nb_errors: &mut u32) -> i32 {
        *nb_entries = 0;
        let fd = match self.open_dir(&task.path) {
            Ok(fd) => fd,
            Err(rc) => {
                self.display(LVL_CRIT, &cat!(b"open failed on ", task.path, b" (", strerror(-rc).as_bytes(), b")"));
                *nb_errors += 1;
                self.check_dir_error(rc);
                return rc;
            }
        };
        self.display(LVL_FULL, &cat!(b"Setting task ", task.path, format!(" fd {fd}").as_bytes()));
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
                if name == b"." || name == b".." {
                    continue;
                }
                *nb_entries += 1;
                if self.process_one_entry(ep, task, &name, fd) != 0 {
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
        // SAFETY: closing the descriptor opened above
        unsafe { libc::close(fd) };
        out
    }

    /// push_dir_list: one task per scan_only directory
    fn push_dir_list(&mut self, task: &Task) -> i32 {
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
            self.create_child_task(path, st, task, Some(dir));
        }
        0
    }

    /// process_one_task
    fn process_one_task(&mut self, ep: &EntryProcessor, task: &Task, nb_entries: &mut u32, nb_errors: &mut u32) -> i32 {
        let mut task_root;
        let task = if task.is_root {
            task_root = Task { path: task.path.clone(), depth: 0, dir_id: task.dir_id, dir_md: task.dir_md,
                               parent_id: None, is_root: true, partial_scan_root: task.partial_scan_root.clone() };
            match stat(&task_root.path) {
                Ok(st) => task_root.dir_md = st,
                Err(rc) => {
                    self.display(LVL_CRIT, &cat!(b"stat failed on ", task_root.path, b" (", strerror(-rc).as_bytes(), b")"));
                    self.display(LVL_CRIT, b"Error accessing filesystem: exiting");
                    std::process::exit(1);
                }
            }
            if self.check_entry_dev(task_root.dir_md.st_dev, &task_root.path.clone(), true) != 0 {
                task_root.dir_md.st_dev = self.root_dev;
            }
            task_root.dir_id = EntryId { fs_key: self.fs_key, inode: task_root.dir_md.st_ino };
            &task_root
        } else {
            task
        };
        let partial = task.partial_scan_root.clone().filter(|r| task.path.len() < r.len());
        if let Some(root) = partial {
            if !root.starts_with(&task.path) {
                self.display(LVL_CRIT, &cat!(b"ERROR: ", root, b" is supposed to be under ", task.path));
                *nb_errors += 1;
                return -libc::EINVAL;
            }
            let name = next_name(&task.path, &root);
            self.display(LVL_DEBUG, &cat!(b"Partial scan: processing '", name, b"' in ", task.path));
            let rc = self.process_one_entry(ep, task, &name, -1);
            if rc != 0 {
                *nb_errors += 1;
                return rc;
            }
        } else if task.depth == 0 && !self.cfg.dir_list.is_empty() {
            let rc = self.push_dir_list(task);
            if rc != 0 {
                *nb_errors += 1;
                return rc;
            }
        } else {
            let rc = self.process_one_dir(ep, task, nb_entries, nb_errors);
            if rc != 0 {
                return rc;
            }
        }
        if task.depth > 0 {
            let t = now() as u32;
            let mut a = AttrSet::default();
            if let Some(p) = task.parent_id {
                a.mask.set_index(ATTR_INDEX_PARENT_ID);
                a.parent_id = p;
            }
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
            stat2attrs(&task.dir_md, &mut a, self.numbers, self.g.last_access_only_atime);
            a.mask.set_index(ATTR_INDEX_MD_UPDATE);
            a.mask.set_index(ATTR_INDEX_PATH_UPDATE);
            a.md_update = t;
            a.path_update = t;
            ep.push(Op { entry_id: Some(task.dir_id), fs_attrs: a, ..Op::default() }, STAGE_GET_INFO_DB);
        }
        0
    }

    /// Robinhood_StatsScan's numbers, while the scan runs:
    /// (scanned, errors, avg ms/entry, current ms/entry)
    fn stats(&self) -> (u32, u32, f64, f64) {
        if self.entries_handled == 0 {
            return (0, self.entries_errors, 0.0, 0.0);
        }
        let avg = self.time_consumed.as_secs_f64() * 1000.0 / self.entries_handled as f64;
        let cur = self.last_processing_time.as_secs_f64() * 1000.0;
        (self.entries_handled, self.entries_errors, avg, cur)
    }

    /// FSScan_StoreStats (a scan running)
    fn store_stats(&mut self, lmgr: &mut Lmgr) {
        self.update_max_usage();
        let _ = lmgr.set_var(vars::LAST_SCAN_NB_THREADS, (self.cfg.nb_threads_scan as i32).to_string().as_bytes());
        if self.last_action > 0 {
            let _ = lmgr.set_var(vars::LAST_SCAN_LAST_ACTION_TIME, (self.last_action as u64).to_string().as_bytes());
        }
        let (scanned, errors, avg, cur) = self.stats();
        if scanned > 0 {
            let _ = lmgr.set_var(vars::LAST_SCAN_ENTRIES_SCANNED, scanned.to_string().as_bytes());
            let _ = lmgr.set_var(vars::LAST_SCAN_ERRORS, errors.to_string().as_bytes());
            let _ = lmgr.set_var(vars::LAST_SCAN_AVGMSPE, format!("{avg:.2}").as_bytes());
            let _ = lmgr.set_var(vars::LAST_SCAN_CURMSPE, format!("{cur:.2}").as_bytes());
        }
        let _ = lmgr.set_var(vars::LAST_SCAN_TIMEOUTS, b"0");
    }

    /// TerminateScan
    fn terminate_scan(&mut self, ep: &EntryProcessor, complete: bool, end: i64) {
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
            if self.nogc || (self.is_first_scan && self.partial_scan_root.is_none()) {
                gc.what = "End of flush";
            } else {
                gc.gc_names = true;
                gc.gc_entries = !(self.partial_scan_root.is_some() && ep.ctx.pols.manage_deleted);
                gc.attrs.mask.set_index(ATTR_INDEX_MD_UPDATE);
                gc.attrs.md_update = self.scan_start_time as u32;
            }
            if let Some(r) = &self.partial_scan_root {
                gc.attrs.mask.set_index(ATTR_INDEX_FULLPATH);
                gc.attrs.fullpath = r.clone();
            }
            // the special operation, after every other: wait for its callback
            ep.push_special_and_wait(Op { gc: Some(gc), ..Op::default() }, STAGE_RM_OLD_ENTRIES);
        }
        self.display(LVL_EVENT, &cat!(b"File list of ", self.root_name(), b" has been updated"));
        self.display(LVL_VERB, b"Sending batched alerts, if any");
        if complete {
            if let (Some(cmd), Some(reg)) = (&self.cfg.completion_command, self.reg) {
                self.run_completion_command(cmd, reg);
            }
        }
    }

    /// TerminateScan: the scan completion command, with only the global
    /// standard parameters (no entry attributes, nor action parameters,
    /// nor additional parameters), its error lines logged at EVENT level
    fn run_completion_command(&self, cmd: &[Vec<u8>], reg: &lamplighter_config::smi::Registry) {
        use lamplighter_tools::exec;
        let descr = format!("scan completion command '{}'", String::from_utf8_lossy(&cmd[0]));
        let ctx = exec::SubstCtx { log: &self.log, reg, id: None, attrs: None, addl: &[], fsname: &self.fsname,
                                   fs_path: &self.g.fs_path, cfg_path: &self.cfg_path };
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
