// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills

//! dbtest (Rust side): load a configuration as the tools do, connect to the
//! database, run each query given on the command line and print its
//! result, as rust/difftest/c/dbtest.c does with the C list manager.
//!
//! Usage: dbtest FILE [QUERY...]   (a QUERY "esc:TEXT" prints TEXT escaped)

use std::io::Write;
use std::os::unix::ffi::OsStrExt;

use lamplighter_config::load::{load, ALWAYS};
use lamplighter_listmgr::mysql::Conn;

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
        eprintln!("usage: dbtest FILE [QUERY...]");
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
    let lmgr = loaded.lmgr.as_ref().expect("the ListManager module");
    let mut conn = match Conn::connect(lmgr, &loaded.log_state) {
        Ok(c) => {
            let _ = out.write_all(b"connect rc=0\n");
            c
        }
        Err(rc) => {
            let _ = writeln!(out, "connect rc={rc}");
            let _ = out.flush();
            std::process::exit(1);
        }
    };
    let log = loaded.log_state.clone();
    for a in &args[2..] {
        let q = a.as_bytes();
        if let Some(text) = q.strip_prefix(b"esc:") {
            let _ = out.write_all(&[b"escaped ".as_slice(), &esc(&conn.escape(text)), b"\n"].concat());
            continue;
        }
        let _ = out.flush();
        let r = conn.exec(q, true, false);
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
