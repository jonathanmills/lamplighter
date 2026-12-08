// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/robinhood/rbh_find_printf.c
// (Copyright 2016 Cray Inc., CeCILL).

//! `-printf`: the format string is split into chunks with one directive
//! each, each chunk's format adapted to C's printf (e.g. "%s", the size,
//! becomes "%zu"). The chunks are printed with libc's printf family and
//! strftime, so widths, flags and odd formats behave exactly as in C.
//!
//! Each chunk starts empty. (C reused one chunk structure while parsing,
//! so a chunk kept the fields it did not set from the previous one: in
//! `%A{%Y}|%TY` the second directive kept the strftime format `%Y` and
//! printed a literal "%Y" instead of the year. Fixed.)

use std::ffi::CString;
use std::os::raw::c_char;

use lamplighter_config::attrs::*;
use lamplighter_config::cat;
use lamplighter_config::logs::{self, LogState, LVL_CRIT};
use lamplighter_config::smi::{DbType, Registry, SmAttr};
use lamplighter_listmgr::attrset::AttrSet;
use lamplighter_listmgr::fsinfo::EntryId;
use lamplighter_tools::{class_format, mode_string, Out};

use crate::{type2char, type2onechar, FIND_TAG};

/// The status sub-directive (a status manager's status, "%Rm{x.status}")
const SUB_DIRECTIVE_STATUS: u32 = 0x7876;

#[derive(Clone, Default)]
pub struct Chunk {
    /// main directive (e.g. "%p" -> 'p'; 'z' for a NUL byte; 0 for none)
    directive: u8,
    /// sub directive (e.g. "%Rf" -> 'f')
    sub: u32,
    format: Vec<u8>,
    /// a whole strftime format, from "%A{...}"
    time_format: Option<Vec<u8>>,
    /// the status manager attribute of "%Rm{...}"
    sm: Option<SmAttr>,
}

/// A value for a C printf conversion.
enum Arg<'a> {
    None,
    Str(&'a [u8]),
    U64(u64),
    U32(u32),
    I32(i32),
}

/// snprintf(format, arg): C's formatting of one value (the format ends at
/// a NUL byte, as in C).
fn cfmt(format: &[u8], arg: Arg) -> Vec<u8> {
    let f = CString::new(lamplighter_config::cstr(format)).expect("cut at NUL");
    let sv = match &arg {
        Arg::Str(v) => CString::new(lamplighter_config::cstr(v)).expect("cut at NUL"),
        _ => CString::default(),
    };
    let call = |buf: *mut c_char, n: usize| -> i32 {
        // SAFETY: the format has at most one conversion, matching the
        // argument given (C builds the same formats with the same values).
        unsafe {
            match &arg {
                Arg::None => libc::snprintf(buf, n, f.as_ptr()),
                Arg::Str(_) => libc::snprintf(buf, n, f.as_ptr(), sv.as_ptr()),
                Arg::U64(v) => libc::snprintf(buf, n, f.as_ptr(), *v as libc::c_ulong),
                Arg::U32(v) => libc::snprintf(buf, n, f.as_ptr(), *v as libc::c_uint),
                Arg::I32(v) => libc::snprintf(buf, n, f.as_ptr(), *v as libc::c_int),
            }
        }
    };
    let n = call(std::ptr::null_mut(), 0);
    if n < 0 {
        return Vec::new();
    }
    let mut buf = vec![0u8; n as usize + 1];
    call(buf.as_mut_ptr() as *mut c_char, buf.len());
    buf.truncate(n as usize);
    buf
}

fn crit(log: &LogState, msg: &[u8]) {
    logs::display(log, LVL_CRIT, FIND_TAG, msg);
}

/// What parsing needs.
pub struct Ctx<'a> {
    pub log: &'a LogState,
    pub reg: &'a Registry,
    pub numbers: bool,
}

/// extract_field_width: "-" and digits
fn field_width(s: &[u8], mut pos: usize, format: &mut Vec<u8>) -> usize {
    if s.get(pos) == Some(&b'-') {
        format.push(b'-');
        pos += 1;
    }
    while let Some(&c) = s.get(pos).filter(|c| c.is_ascii_digit()) {
        format.push(c);
        pos += 1;
    }
    pos
}

/// append_time_format, at the directive character: the position of the
/// last character used
fn time_format(ctx: &Ctx, s: &[u8], mut pos: usize, chunk: &mut Chunk) -> Option<usize> {
    pos += 1;
    let Some(&c) = s.get(pos) else {
        crit(ctx.log, b"Error: incomplete time format at end of format string");
        return None;
    };
    if c == b'{' {
        let mut tf = Vec::new();
        chunk.format.push(b's');
        pos += 1;
        while let Some(&c) = s.get(pos).filter(|&&c| c != b'}') {
            tf.push(c);
            pos += 1;
        }
        chunk.time_format = Some(tf);
        if s.get(pos) != Some(&b'}') {
            crit(ctx.log, b"Error: invalid string format");
            return None;
        }
    } else if c == b'E' || c == b'O' {
        chunk.format.push(c);
        pos += 1;
        let Some(&d) = s.get(pos) else {
            crit(ctx.log, b"Error: incomplete time format at end of format string");
            return None;
        };
        chunk.format.push(d);
    } else {
        chunk.format.push(c);
    }
    Some(pos)
}

/// parse_escaped_int: the bytes read, 0 for no number, -1 for a NUL byte
/// that needs a chunk of its own
fn escaped_int(s: &[u8], pos: usize, chunk: &mut Chunk, base: i32) -> isize {
    let numread = if base == 8 { 3 } else { 2 };
    let mut v: Vec<u8> = s[pos.min(s.len())..].iter().take(numread).copied().take_while(|&c| c != 0).collect();
    v.push(0);
    let mut end: *mut c_char = std::ptr::null_mut();
    // SAFETY: a NUL-terminated buffer; end points into it.
    let (val, used) = unsafe {
        let val = libc::strtol(v.as_ptr() as *const c_char, &mut end, base);
        (val, end.offset_from(v.as_ptr() as *const c_char))
    };
    if used == 0 {
        return 0;
    }
    if val == 0 {
        if chunk.directive != 0 {
            return -1;
        }
        chunk.format.extend_from_slice(b"%c");
        chunk.directive = b'z';
    } else if val as u8 == b'%' {
        chunk.format.extend_from_slice(b"%%");
    } else {
        chunk.format.push(val as u8);
    }
    used
}

/// extract_chunk: the position after the chunk, None on error
fn extract_chunk(ctx: &Ctx, s: &[u8], mut pos: usize, chunk: &mut Chunk, disp: &mut AttrMask) -> Option<usize> {
    chunk.directive = 0;
    while pos < s.len() {
        let c = s[pos];
        if c != b'%' {
            if c == b'\\' {
                pos += 1;
                match s.get(pos).copied().unwrap_or(0) {
                    b'\\' => chunk.format.push(b'\\'),
                    b'n' => chunk.format.push(b'\n'),
                    b't' => chunk.format.push(b'\t'),
                    b'x' => {
                        let rc = escaped_int(s, pos + 1, chunk, 16);
                        if rc == 0 {
                            crit(ctx.log, b"Error: invalid \\x not followed by hex in format string");
                            return None;
                        }
                        if rc == -1 {
                            return Some(pos - 1);
                        }
                        pos += rc as usize;
                    }
                    0 => {
                        crit(ctx.log, b"Error: lone \\ at end of format string");
                        return None;
                    }
                    d if (b'0'..=b'7').contains(&d) => {
                        let rc = escaped_int(s, pos, chunk, 8);
                        if rc == -1 {
                            return Some(pos - 1);
                        }
                        pos += rc as usize - 1;
                    }
                    d => {
                        crit(ctx.log, &cat!(b"Error: unrecognized escape code \\", [d]));
                        return None;
                    }
                }
            } else {
                chunk.format.push(c);
            }
            pos += 1;
            continue;
        }
        if chunk.directive != 0 {
            return Some(pos);
        }
        pos += 1;
        if pos >= s.len() {
            crit(ctx.log, b"Error: lone % at end of format string");
            return None;
        }
        if s[pos] == b'%' {
            chunk.format.extend_from_slice(b"%%");
            pos += 1;
            continue;
        }
        chunk.format.push(b'%');
        pos = field_width(s, pos, &mut chunk.format);
        let d = s.get(pos).copied().unwrap_or(0);
        chunk.directive = d;
        let std = |disp: &mut AttrMask, i: u32| disp.std |= mask(i);
        match d {
            b'A' => {
                std(disp, ATTR_INDEX_LAST_ACCESS);
                pos = time_format(ctx, s, pos, chunk)?;
            }
            b'b' => {
                std(disp, ATTR_INDEX_BLOCKS);
                chunk.format.extend_from_slice(b"zu");
            }
            b'C' => {
                std(disp, ATTR_INDEX_LAST_MDCHANGE);
                pos = time_format(ctx, s, pos, chunk)?;
            }
            b'd' => {
                std(disp, ATTR_INDEX_DEPTH);
                chunk.format.push(b'u');
            }
            b'f' => {
                std(disp, ATTR_INDEX_NAME);
                chunk.format.push(b's');
            }
            b'g' | b'u' => {
                std(disp, if d == b'g' { ATTR_INDEX_GID } else { ATTR_INDEX_UID });
                chunk.format.push(if ctx.numbers { b'd' } else { b's' });
            }
            b'M' => {
                std(disp, ATTR_INDEX_MODE);
                chunk.format.push(b's');
            }
            b'm' => {
                std(disp, ATTR_INDEX_MODE);
                chunk.format.push(b'o');
            }
            b'n' => {
                std(disp, ATTR_INDEX_NLINK);
                chunk.format.push(b'u');
            }
            b'p' => chunk.format.push(b's'),
            b's' => {
                std(disp, ATTR_INDEX_SIZE);
                chunk.format.extend_from_slice(b"zu");
            }
            b'T' => {
                std(disp, ATTR_INDEX_LAST_MOD);
                pos = time_format(ctx, s, pos, chunk)?;
            }
            b'Y' => {
                std(disp, ATTR_INDEX_TYPE);
                chunk.format.push(b's');
            }
            b'y' => {
                std(disp, ATTR_INDEX_TYPE);
                chunk.format.push(b'c');
            }
            b'R' => {
                pos += 1;
                let sd = s.get(pos).copied().unwrap_or(0);
                chunk.sub = sd as u32;
                match sd {
                    b'C' => {
                        std(disp, ATTR_INDEX_CREATION_TIME);
                        pos = time_format(ctx, s, pos, chunk)?;
                    }
                    b'c' => {
                        std(disp, ATTR_INDEX_FILECLASS);
                        chunk.format.push(b's');
                    }
                    b'f' => chunk.format.push(b's'),
                    b'P' => {
                        std(disp, ATTR_INDEX_PROJID);
                        chunk.format.push(b'u');
                    }
                    b'm' => {
                        pos += 1;
                        pos = match mod_attr(ctx, s, pos, chunk) {
                            Some(p) => p,
                            None => {
                                crit(ctx.log, b"Error: cannot extract module attribute name, or invalid name");
                                return None;
                            }
                        };
                        let sm = chunk.sm.expect("set by mod_attr");
                        disp.set_index(sm.index());
                        match sm {
                            SmAttr::Status { .. } => {
                                chunk.sub = SUB_DIRECTIVE_STATUS;
                                chunk.format.push(b's');
                            }
                            SmAttr::Info { def, .. } => match def.db_type {
                                DbType::Uint | DbType::Bool => chunk.format.push(b'u'),
                                DbType::Int => chunk.format.push(b'i'),
                                DbType::Text => chunk.format.push(b's'),
                                t => crit(ctx.log, format!("Error: unsupported database format {}", t as i32).as_bytes()),
                            },
                        }
                    }
                    b'o' => {
                        std(disp, ATTR_INDEX_STRIPE_ITEMS);
                        chunk.format.push(b's');
                    }
                    b'p' => {
                        std(disp, ATTR_INDEX_PARENT_ID);
                        chunk.format.push(b's');
                    }
                    0 => {
                        crit(ctx.log, b"Error: lone %R at end of format string");
                        return None;
                    }
                    x => {
                        crit(ctx.log, &cat!(b"Error: unrecognized format %R", [x]));
                        return None;
                    }
                }
            }
            0 => {
                crit(ctx.log, b"Error: lone % at end of format string");
                return None;
            }
            x => {
                crit(ctx.log, &cat!(b"Error: unrecognized format %", [x]));
                return None;
            }
        }
        pos += 1;
    }
    Some(pos)
}

/// extract_mod_attr: "{<instance>.<attribute>}"; the position of '}'
fn mod_attr(ctx: &Ctx, s: &[u8], pos: usize, chunk: &mut Chunk) -> Option<usize> {
    if s.get(pos) != Some(&b'{') {
        return None;
    }
    let start = pos + 1;
    let end = start + s.get(start..)?.iter().position(|&c| c == b'}')?;
    let name = &s[start..end];
    let dot = name.iter().position(|&c| c == b'.')?;
    let smi = ctx.reg.by_name(&name[..dot])?;
    chunk.sm = Some(ctx.reg.attr_get(ctx.log, Some(smi.smi_index), &name[dot + 1..])?);
    Some(end)
}

/// prepare_printf_format: the chunks, or None after an error (logged).
/// The attributes the directives need are added to `disp`.
pub fn prepare(ctx: &Ctx, format: &[u8], disp: &mut AttrMask) -> Option<Vec<Chunk>> {
    let mut chunks = Vec::new();
    let mut cur: Chunk;
    let mut pos = 0;
    while pos < format.len() {
        cur = Chunk { format: Vec::with_capacity(50), ..Chunk::default() };
        let r = extract_chunk(ctx, format, pos, &mut cur, disp);
        chunks.push(cur.clone());
        pos = r?;
    }
    Some(chunks)
}

/// escape_name: unprintable characters and '\' as "\ooo"
fn escape_name(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    for &c in lamplighter_config::cstr(s) {
        if (0x20..0x7f).contains(&c) && c != b'\\' {
            out.push(c);
        } else {
            out.extend_from_slice(format!("\\{c:03o}").as_bytes());
        }
    }
    out
}

/// printf_date
fn date(chunk: &Chunk, t: u64, out: &mut Out) {
    let tt = t as u32 as libc::time_t;
    let mut buf = [0u8; 1000];
    let fmt = chunk.time_format.as_deref().unwrap_or(&chunk.format);
    let f = CString::new(lamplighter_config::cstr(fmt)).expect("cut at NUL");
    // SAFETY: localtime's static result is used at once; strftime writes
    // at most 1000 bytes into buf.
    let n = unsafe {
        let tm = libc::localtime(&tt);
        if tm.is_null() {
            out.write(b"(none)");
            return;
        }
        libc::strftime(buf.as_mut_ptr() as *mut c_char, buf.len(), f.as_ptr(), tm)
    };
    if n >= buf.len() - 1 {
        out.write(b"(date output truncated)");
    } else if n == 0 {
        // an error or an empty string: nothing
    } else if chunk.time_format.is_some() {
        out.write(&cfmt(&chunk.format, Arg::Str(&buf[..n])));
    } else {
        out.write(&buf[..n]);
    }
}

/// printf_entry
pub fn print_entry(chunks: &[Chunk], fullname: Option<&[u8]>, id: &EntryId, a: &AttrSet, escaped: bool, numbers: bool,
                   out: &mut Out) {
    for c in chunks {
        let f = &c.format;
        match c.directive {
            0 => out.write(&cfmt(f, Arg::None)),
            b'A' => date(c, a.last_access, out),
            b'b' => out.write(&cfmt(f, Arg::U64(a.blocks))),
            b'C' => date(c, a.last_mdchange, out),
            b'd' => out.write(&cfmt(f, Arg::U32(a.depth))),
            b'f' => out.write(&cfmt(f, Arg::Str(&a.name))),
            b'g' | b'u' => {
                let o = if c.directive == b'g' { &a.gid } else { &a.uid };
                out.write(&if numbers { cfmt(f, Arg::I32(o.num)) } else { cfmt(f, Arg::Str(&o.txt)) });
            }
            b'm' => out.write(&cfmt(f, Arg::U32(a.mode))),
            b'M' => out.write(&cfmt(f, Arg::Str(&mode_string(a.mode)))),
            b'n' => out.write(&cfmt(f, Arg::U32(a.nlink as u32))),
            b'p' => {
                // printf("%s", NULL) prints "(null)"
                let name = fullname.unwrap_or(b"(null)");
                if escaped {
                    out.write(&cfmt(f, Arg::Str(&escape_name(name))));
                } else {
                    out.write(&cfmt(f, Arg::Str(name)));
                }
            }
            b's' => out.write(&cfmt(f, Arg::U64(a.size))),
            b'T' => date(c, a.last_mod, out),
            b'Y' => {
                let t: &str = if a.has(ATTR_INDEX_TYPE) { type2char(&a.type_) } else { "?" };
                out.write(&cfmt(f, Arg::Str(t.as_bytes())));
            }
            b'y' => {
                let t = if a.has(ATTR_INDEX_TYPE) { type2onechar(&a.type_) } else { b'?' };
                out.write(&cfmt(f, Arg::I32(t as i32)));
            }
            b'z' => out.write(&cfmt(f, Arg::I32(0))),
            b'R' => match c.sub {
                s if s == b'C' as u32 => date(c, a.creation_time, out),
                s if s == b'c' as u32 => {
                    let cl = if a.has(ATTR_INDEX_FILECLASS) { Some(a.fileclass.as_slice()) } else { None };
                    out.write(&cfmt(f, Arg::Str(class_format(cl))));
                }
                s if s == b'f' as u32 => out.write(&cfmt(f, Arg::Str(id.nobrace().as_bytes()))),
                s if s == b'P' as u32 => out.write(&cfmt(f, Arg::U32(if a.has(ATTR_INDEX_PROJID) { a.projid } else { 0 }))),
                s if s == b'm' as u32 => {
                    let Some(SmAttr::Info { def, index, .. }) = c.sm else { continue };
                    match a.sm_info_of(index) {
                        Some(v) => {
                            let int = || lamplighter_config::cvt::scan_int(v).1;
                            match def.db_type {
                                DbType::Uint => out.write(&cfmt(f, Arg::U32(int() as u32))),
                                DbType::Int => out.write(&cfmt(f, Arg::I32(int()))),
                                DbType::Bool => out.write(&cfmt(f, Arg::U32((int() != 0) as u32))),
                                DbType::Text => out.write(&cfmt(f, Arg::Str(v))),
                                _ => {}
                            }
                        }
                        None => match def.db_type {
                            DbType::Uint | DbType::Int => out.write(&cfmt(f, Arg::I32(0))),
                            DbType::Text => out.write(&cfmt(f, Arg::Str(b"[n/a]"))),
                            _ => {}
                        },
                    }
                }
                SUB_DIRECTIVE_STATUS => {
                    let Some(SmAttr::Status { smi }) = c.sm else { continue };
                    out.write(&cfmt(f, Arg::Str(a.status_of(smi).unwrap_or(b"[n/a]"))));
                }
                // %Ro and %Rp: Lustre builds only (nothing printed elsewhere)
                s if crate::LUSTRE && s == b'o' as u32 => {
                    if a.has(ATTR_INDEX_STRIPE_ITEMS) && !a.stripe_items.is_empty() {
                        out.write(&cfmt(f, Arg::Str(&lamplighter_listmgr::attrset::stripe_list(&a.stripe_items))));
                    }
                }
                s if crate::LUSTRE && s == b'p' as u32 => out.write(&cfmt(f, Arg::Str(a.parent_id.nobrace().as_bytes()))),
                _ => {}
            },
            _ => {}
        }
    }
}
