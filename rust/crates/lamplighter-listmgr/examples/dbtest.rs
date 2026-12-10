// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills

//! dbtest (Rust side): load a configuration as the tools do, then run each
//! argument in order, as rust/difftest/c/dbtest.c does with the C list
//! manager: an SQL query (connecting first, if needed), "esc:TEXT", or an
//! action run as lux-du runs it: @initfs, @lmgrinit (report-only),
//! @checklastfs; or as the daemon runs it: @lmgrcreate (ListMgr_Init:
//! create what is missing), @lmgralter (with --alter-db).

use std::io::Write;
use std::os::unix::ffi::OsStrExt;

use lamplighter_config::load::{load, ALWAYS};
use lamplighter_listmgr::fsinfo::FsInfo;
use lamplighter_listmgr::mysql::Conn;
use lamplighter_listmgr::schema::Schema;

fn esc(s: &[u8]) -> Vec<u8> {
    let mut out = vec![b'"'];
    for &c in lamplighter_config::cstr(s) {
        if c < 0x20 || c >= 0x7f || c == b'"' || c == b'\\' {
            out.extend_from_slice(format!("\\x{c:02x}").as_bytes());
        } else {
            out.push(c);
        }
    }
    out.push(b'"');
    out
}

fn main() {
    let args: Vec<_> = std::env::args_os().collect();
    if args.len() < 2 {
        eprintln!("usage: dbtest FILE [ARG...]");
        std::process::exit(2);
    }
    let mut out = std::io::stdout();
    let loaded = match load(args[1].as_bytes(), ALWAYS) {
        Ok(l) => l,
        Err(e) => {
            let _ = out.write_all(&[b"ERROR ".as_slice(), &esc(&e.0), b"\n"].concat());
            std::process::exit(1);
        }
    };
    let _ = out.write_all(b"OK\n");
    let log = loaded.log_state.clone();
    let lmgr = loaded.lmgr.as_ref().expect("the ListManager module");
    let g = loaded.global.as_ref().expect("the General module");
    let mut schema = Schema::new(&loaded.registry, g.uid_gid_as_numbers, g.lustre_projid);
    let mut fs = FsInfo::default();
    let mut conn: Option<Conn> = None;
    for a in &args[2..] {
        let q = a.as_bytes();
        let _ = out.flush();
        match q {
            b"@initfs" => {
                let rc = match FsInfo::init(&log, g) {
                    Ok(f) => {
                        fs = f;
                        0
                    }
                    Err(rc) => rc,
                };
                let _ = writeln!(out, "initfs rc={rc} fs_key={:X} root={}", fs.fs_key, fs.root_id.nobrace());
                continue;
            }
            b"@lmgrinit" => {
                let rc = lamplighter_listmgr::init::init_report_only(lmgr, &mut schema, &log);
                let _ = writeln!(out, "lmgrinit rc={rc} acct={}", (lmgr.acct && !schema.acct_disabled) as i32);
                continue;
            }
            b"@lmgrcreate" | b"@lmgralter" => {
                let flags = if q == b"@lmgralter" { lamplighter_listmgr::init::LIF_ALTER_DB } else { 0 };
                let rc = lamplighter_listmgr::init::init(lmgr, &mut schema, &log, flags);
                let _ = writeln!(out, "{} rc={rc}", if flags != 0 { "lmgralter" } else { "lmgrcreate" });
                continue;
            }
            b"@checklastfs" => {
                let rc = lamplighter_listmgr::lmgr::check_last_fs(lmgr, g, &fs, &log);
                let _ = writeln!(out, "checklastfs rc={rc}");
                continue;
            }
            _ => {}
        }
        if conn.is_none() {
            match Conn::connect(lmgr, &log) {
                Ok(c) => {
                    let _ = out.write_all(b"connect rc=0\n");
                    conn = Some(c);
                }
                Err(rc) => {
                    let _ = writeln!(out, "connect rc={rc}");
                    let _ = out.flush();
                    std::process::exit(1);
                }
            }
        }
        let c = conn.as_mut().expect("connected");
        if let Some(text) = q.strip_prefix(b"esc:") {
            let _ = out.write_all(&[b"escaped ".as_slice(), &esc(&c.escape(text)), b"\n"].concat());
            continue;
        }
        let r = c.exec(q, true, false);
        let rc = match &r { Ok(_) => 0, Err(rc) => *rc };
        let _ = out.write_all(&[b"query ".as_slice(), &esc(q), format!(" rc={rc}\n").as_bytes()].concat());
        let Ok(Some(mut res)) = r else { continue };
        let _ = writeln!(out, "rows={}", res.num_rows());
        while let Ok(Some(row)) = res.next_record(&log, 64) {
            let mut line = b"row".to_vec();
            for f in &row {
                let Some(f) = f else { break };
                line.push(b' ');
                line.extend_from_slice(&esc(f));
            }
            line.push(b'\n');
            let _ = out.write_all(&line);
        }
    }
    let _ = out.flush();
}
