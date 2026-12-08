// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills

//! wrtest (Rust side): the list manager's writes, run as
//! rust/difftest/c/wrtest.c runs them with the C list manager (stage 5a).
//! See that file for the operations.

use std::io::Write;
use std::os::unix::ffi::OsStrExt;

use lamplighter_config::attrs::*;
use lamplighter_config::load::{load, ALWAYS};
use lamplighter_config::smi::{DbType, Registry};
use lamplighter_listmgr::attrset::{id2pk, pk2id, AttrSet};
use lamplighter_listmgr::filter::{Cmp, FValue, Filter, FILTER_FLAG_NOT, FILTER_FLAG_OR};
use lamplighter_listmgr::fsinfo::EntryId;
use lamplighter_listmgr::lmgr::Lmgr;
use lamplighter_listmgr::mysql::Conn;
use lamplighter_listmgr::schema::{Schema, ATTR_COUNT, FIELD_INFOS};
use lamplighter_listmgr::get::IterOpt;
use lamplighter_listmgr::{remove, tags, write};
use lamplighter_config::logs::LogState;

/// RBH_LOGIN_MAX
const LOGIN_MAX: usize = 128;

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

/// %XX escapes
fn unescape(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'%' && i + 2 < s.len() {
            let h = std::str::from_utf8(&s[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok());
            out.push(h.unwrap_or(0));
            i += 3;
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    // a C string ends at the first NUL
    lamplighter_config::cstr(&out).to_vec()
}

/// sscanf("%d") and friends, on the well-formed numbers the cases use
fn num(v: &[u8]) -> Option<i64> {
    let s = std::str::from_utf8(v).ok()?.trim_start();
    s.parse::<i64>().ok().or_else(|| s.parse::<u64>().ok().map(|u| u as i64))
}

fn bounded(v: &[u8], size: usize) -> Vec<u8> {
    v[..v.len().min(size)].to_vec()
}

/// One attribute, by its column name (set_attr in wrtest.c)
fn set_attr(reg: &Registry, numbers: bool, a: &mut AttrSet, col: &[u8], v: &[u8]) -> Option<()> {
    for i in 0..ATTR_COUNT {
        let fi = &FIELD_INFOS[i as usize];
        if fi.name.as_bytes() != col {
            continue;
        }
        let n = || num(v);
        match i {
            ATTR_INDEX_PARENT_ID => a.parent_id = pk2id(v)?,
            ATTR_INDEX_NAME => a.name = bounded(v, fi.size as usize),
            ATTR_INDEX_PATH_UPDATE => a.path_update = n()? as u32,
            ATTR_INDEX_FULLPATH => a.fullpath = bounded(v, fi.size as usize),
            ATTR_INDEX_DEPTH => a.depth = n()? as u32,
            ATTR_INDEX_DIRCOUNT => a.dircount = n()? as u32,
            ATTR_INDEX_AVGSIZE => a.avgsize = n()? as u64,
            ATTR_INDEX_UID | ATTR_INDEX_GID => {
                let o = if i == ATTR_INDEX_UID { &mut a.uid } else { &mut a.gid };
                if numbers {
                    o.num = n()? as i32;
                } else {
                    o.txt = bounded(v, LOGIN_MAX - 1);
                }
            }
            ATTR_INDEX_PROJID => a.projid = n()? as u32,
            ATTR_INDEX_SIZE => a.size = n()? as u64,
            ATTR_INDEX_BLOCKS => a.blocks = n()? as u64,
            ATTR_INDEX_CREATION_TIME => a.creation_time = n()? as u32 as u64,
            ATTR_INDEX_LAST_ACCESS => a.last_access = n()? as u32 as u64,
            ATTR_INDEX_LAST_MOD => a.last_mod = n()? as u32 as u64,
            ATTR_INDEX_LAST_MDCHANGE => a.last_mdchange = n()? as u32 as u64,
            ATTR_INDEX_TYPE => a.type_ = bounded(v, fi.size as usize),
            ATTR_INDEX_MODE => a.mode = n()? as u16 as u32,
            ATTR_INDEX_NLINK => a.nlink = n()? as u32 as u64,
            ATTR_INDEX_MD_UPDATE => a.md_update = n()? as u32,
            ATTR_INDEX_INVALID => a.invalid = n()? != 0,
            ATTR_INDEX_FILECLASS => a.fileclass = bounded(v, fi.size as usize),
            ATTR_INDEX_CLASS_UPDATE => a.class_update = n()? as u32,
            ATTR_INDEX_LINK => a.link = bounded(v, fi.size as usize),
            ATTR_INDEX_RM_TIME => a.rm_time = n()? as u32,
            _ => return None,
        }
        a.mask.set_index(i);
        return Some(());
    }
    for smi in &reg.instances {
        if smi.db_field != col {
            continue;
        }
        let k = smi.smi_index as usize;
        if a.status.len() <= k {
            a.status.resize(k + 1, None);
        }
        a.status[k] = Some(v.to_vec());
        a.mask.status |= 1 << k;
        return Some(());
    }
    for (k, info) in reg.attrs.iter().enumerate() {
        if info.db_attr_name != col {
            continue;
        }
        if info.def.db_type != DbType::Text {
            num(v)?;
        }
        if a.sm_info.len() <= k {
            a.sm_info.resize(k + 1, None);
        }
        a.sm_info[k] = Some(v.to_vec());
        a.mask.sm_info |= 1u64 << k;
        return Some(());
    }
    None
}

/// "col=val&col=val"
fn parse_attrs(reg: &Registry, numbers: bool, list: &[u8]) -> Option<AttrSet> {
    let mut a = AttrSet::default();
    for item in list.split(|&c| c == b'&').filter(|i| !i.is_empty()) {
        let eq = item.iter().position(|&c| c == b'=')?;
        let (col, v) = (&item[..eq], unescape(&item[eq + 1..]));
        if set_attr(reg, numbers, &mut a, col, &v).is_none() {
            eprintln!("wrtest: cannot set '{}'", String::from_utf8_lossy(col));
            return None;
        }
    }
    Some(a)
}

/// The attribute index of a column (col2index in wrtest.c)
fn col2index(reg: &Registry, col: &[u8]) -> Option<u32> {
    if let Some(i) = (0..ATTR_COUNT).find(|&i| FIELD_INFOS[i as usize].name.as_bytes() == col) {
        return Some(i);
    }
    if let Some(smi) = reg.instances.iter().find(|smi| smi.db_field == col) {
        return Some(ATTR_INDEX_FLG_STATUS | smi.smi_index);
    }
    reg.attrs.iter().position(|a| a.db_attr_name == col).map(|k| ATTR_INDEX_FLG_SMINFO | k as u32)
}

const OPS: [(&str, Cmp); 10] = [("==", Cmp::Equal), ("!=", Cmp::NotEqual), ("<=", Cmp::LessThan), (">=", Cmp::MoreThan),
    ("<<", Cmp::LessThanStrict), (">>", Cmp::MoreThanStrict), ("~~", Cmp::Like), ("!~", Cmp::Unlike),
    ("=null", Cmp::IsNull), ("!null", Cmp::NotNull)];

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// "[or:][not:]col<op>value&..." (parse_filter in wrtest.c)
fn parse_filter(reg: &Registry, log: &LogState, numbers: bool, list: &[u8]) -> Option<Filter> {
    let mut f = Filter::default();
    for mut item in list.split(|&c| c == b'&').filter(|i| !i.is_empty()) {
        let mut flags = 0;
        if let Some(r) = item.strip_prefix(b"or:") {
            flags |= FILTER_FLAG_OR;
            item = r;
        }
        if let Some(r) = item.strip_prefix(b"not:") {
            flags |= FILTER_FLAG_NOT;
            item = r;
        }
        let (pos, (tok, comp)) = OPS.iter().find_map(|op| find(item, op.0.as_bytes()).map(|p| (p, *op)))?;
        let idx = col2index(reg, &item[..pos])?;
        let value = if matches!(comp, Cmp::IsNull | Cmp::NotNull) {
            FValue::Str(None)
        } else {
            let v = unescape(&item[pos + tok.len()..]);
            let t = if idx & ATTR_INDEX_FLG_STATUS != 0 {
                DbType::Text
            } else if idx & ATTR_INDEX_FLG_SMINFO != 0 {
                reg.attrs[(idx & !ATTR_INDEX_FLG_SMINFO) as usize].def.db_type
            } else {
                FIELD_INFOS[idx as usize].db_type
            };
            match t {
                DbType::Id => FValue::Id(pk2id(&v)?),
                DbType::Text | DbType::EnumFtype => FValue::Str(Some(v)),
                DbType::UidGid if !numbers => FValue::Str(Some(v)),
                _ => FValue::Int(num(&v)?),
            }
        };
        f.add(log, idx, comp, value, flags).ok()?;
    }
    Some(f)
}

fn parse_id(s: &[u8]) -> Option<EntryId> {
    pk2id(s)
}

fn main() {
    let args: Vec<_> = std::env::args_os().collect();
    if args.len() < 2 {
        eprintln!("usage: wrtest FILE OP...");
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
    let cfg = loaded.lmgr.as_ref().expect("the ListManager module");
    let g = loaded.global.as_ref().expect("the General module");
    let numbers = g.uid_gid_as_numbers;
    let reg = &loaded.registry;
    let mut schema = Schema::new(reg, numbers, g.lustre_projid);
    schema.fs_path = g.fs_path.clone();
    let mut lmgr: Option<Lmgr> = None;

    let own = |q: &[u8], rows: bool, out: &mut std::io::Stdout| {
        let mut c = match Conn::connect(cfg, &log) {
            Ok(c) => c,
            Err(rc) => {
                let _ = writeln!(out, "connect rc={rc}");
                return;
            }
        };
        match c.exec(q, rows, false) {
            Ok(Some(mut res)) => {
                while let Ok(Some(row)) = res.next_record(&log, 64) {
                    let mut line = b"row".to_vec();
                    for f in &row {
                        line.push(b' ');
                        match f {
                            Some(f) => line.extend_from_slice(&esc(f)),
                            None => line.extend_from_slice(b"NULL"),
                        }
                    }
                    line.push(b'\n');
                    let _ = out.write_all(&line);
                }
            }
            Ok(None) => {}
            Err(rc) if rows => {
                let _ = writeln!(out, "query rc={rc}");
            }
            Err(_) => {}
        }
    };

    for arg in &args[2..] {
        let _ = out.flush();
        let f: Vec<&[u8]> = arg.as_bytes().split(|&c| c == b'|').collect();
        let n = f.len();
        let bad = || -> ! {
            eprintln!("wrtest: bad operation '{}'", arg.to_string_lossy());
            std::process::exit(2);
        };
        match f[0] {
            b"@lmgrinit" => {
                let rc = lamplighter_listmgr::init::init_report_only(cfg, &mut schema, &log);
                let _ = write!(out, "lmgrinit rc={rc}");
                if rc == 0 {
                    let rc = match Lmgr::init_access(cfg, &log) {
                        Ok(l) => {
                            lmgr = Some(l);
                            0
                        }
                        Err(rc) => rc,
                    };
                    let _ = write!(out, " access={rc}");
                }
                let _ = writeln!(out);
                continue;
            }
            b"@clear" => {
                for t in ["ENTRIES", "NAMES", "ANNEX_INFO", "SOFT_RM", "ACCT_STAT"] {
                    own(format!("DELETE FROM {t}").as_bytes(), false, &mut out);
                }
                let _ = writeln!(out, "clear");
                continue;
            }
            b"sql" if n == 2 => {
                own(&unescape(f[1]), false, &mut out);
                let _ = writeln!(out, "sql");
                continue;
            }
            b"classes" if n == 3 => {
                let (Some(id), Some(mut a)) = (parse_id(f[1]), parse_attrs(reg, numbers, f[2])) else { bad() };
                let pols = loaded.policies.as_ref().expect("the policies");
                lamplighter_listmgr::matching::match_classes(&log, &schema, pols, &g.fs_path, numbers, &id, &mut a, None);
                let _ = out.write_all(&[format!("classes fileclass={} class_update={} ", a.has(ATTR_INDEX_FILECLASS) as i32,
                    a.has(ATTR_INDEX_CLASS_UPDATE) as i32).as_bytes(), &esc(&a.fileclass),
                    format!(" {}\n", a.class_update).as_bytes()].concat());
                continue;
            }
            b"scopes" if n == 4 => {
                let (Some(id), Some(a)) = (parse_id(f[1]), parse_attrs(reg, numbers, f[2])) else { bad() };
                let pols = loaded.policies.as_ref().expect("the policies");
                let mut mask = 0u32;
                lamplighter_listmgr::matching::add_matching_scopes_mask(&log, &schema, pols, &g.fs_path, numbers, &id, &a,
                    num(f[3]).unwrap_or(0) != 0, &mut mask);
                let _ = writeln!(out, "scopes {mask:x}");
                continue;
            }
            b"dump" if n == 2 => {
                let t = String::from_utf8_lossy(f[1]);
                let _ = writeln!(out, "dump {t}");
                own(format!("SELECT * FROM {t} ORDER BY 1,2").as_bytes(), true, &mut out);
                continue;
            }
            _ => {}
        }
        let Some(l) = lmgr.as_mut() else { bad() };
        let s = &schema;
        let rc = |r: Result<(), i32>| r.err().unwrap_or(0);
        match f[0] {
            b"exists" if n == 2 => {
                let Some(id) = parse_id(f[1]) else { bad() };
                let _ = writeln!(out, "exists {}", lamplighter_listmgr::get::exists(l, &id));
            }
            b"count" => {
                let (r, c) = match lamplighter_listmgr::get::entry_count(l) {
                    Ok(c) => (0, c),
                    Err(e) => (e, 0),
                };
                let _ = writeln!(out, "count rc={r} {c}");
            }
            b"nbop" => {
                use lamplighter_listmgr::lmgr::*;
                let _ = writeln!(out, "nbop get={} ins={} upd={} rm={}", l.nbop[OPIDX_GET], l.nbop[OPIDX_INSERT],
                    l.nbop[OPIDX_UPDATE], l.nbop[OPIDX_RM]);
            }
            b"force" => {
                l.force_commit = true;
                let _ = writeln!(out, "force");
            }
            b"committed" => {
                let _ = writeln!(out, "committed {}", !(l.commit_behavior > 1 && l.last_commit != 0) as i32);
            }
            b"close" => {
                let r = rc(l.flush_commit());
                lmgr = None;
                let _ = writeln!(out, "close rc={r}");
            }
            b"removenull" if n == 2 => {
                let Some(id) = parse_id(f[1]) else { bad() };
                let _ = writeln!(out, "removenull rc={}", rc(write::remove(l, &id, None, true)));
            }
            b"massrm" | b"masssoftrm" if n == (if f[0] == b"massrm" { 2 } else { 3 }) => {
                let Some(mut filter) = parse_filter(reg, &log, numbers, f[n - 1]) else { bad() };
                let mut cb = |id: &EntryId| {
                    let _ = writeln!(std::io::stdout(), "removed {}", id2pk(id));
                };
                let fl = if filter.is_empty() { None } else { Some(&mut filter) };
                let r = if n == 2 {
                    remove::mass_remove_entries(l, s, fl, Some(&mut cb), numbers)
                } else {
                    let t = num(f[1]).unwrap_or(0);
                    remove::mass_soft_remove(l, s, fl, t, Some(&mut cb), numbers)
                };
                let _ = writeln!(out, "{} rc={}", String::from_utf8_lossy(f[0]), rc(r));
            }
            b"setvar" if n == 3 => {
                let name = String::from_utf8_lossy(f[1]).into_owned();
                let _ = writeln!(out, "setvar rc={}", rc(l.set_var(&name, &unescape(f[2]))));
            }
            b"delvar" if n == 2 => {
                let name = String::from_utf8_lossy(f[1]).into_owned();
                let _ = writeln!(out, "delvar rc={}", rc(l.del_var(&name)));
            }
            b"getvar" if n == 2 => {
                let name = String::from_utf8_lossy(f[1]).into_owned();
                let (r, v) = match l.get_var(&name) {
                    Ok(v) => (0, v),
                    Err(e) => (e, Vec::new()),
                };
                let _ = out.write_all(&[format!("getvar rc={r} value=").as_bytes(), &esc(&v), b"\n"].concat());
            }
            b"tagcreate" | b"tagreset" if n == 3 => {
                let Some(mut filter) = parse_filter(reg, &log, numbers, f[2]) else { bad() };
                let name = String::from_utf8_lossy(f[1]).into_owned();
                let fl = if filter.is_empty() { None } else { Some(&mut filter) };
                let reset = f[0] == b"tagreset";
                let _ = writeln!(out, "{} rc={}", String::from_utf8_lossy(f[0]),
                                 rc(tags::create_tag(l, s, &name, fl, reset, numbers)));
            }
            b"tagdestroy" if n == 2 => {
                let name = String::from_utf8_lossy(f[1]).into_owned();
                let _ = writeln!(out, "tagdestroy rc={}", rc(tags::destroy_tag(l, &name)));
            }
            b"tag" if n == 3 => {
                let Some(id) = parse_id(f[2]) else { bad() };
                let name = String::from_utf8_lossy(f[1]).into_owned();
                let _ = writeln!(out, "tag rc={}", rc(tags::tag_entry(l, &name, &id)));
            }
            b"untagged" if n == 4 => {
                let mut mask = AttrMask::NULL;
                for col in f[2].split(|&c| c == b',').filter(|c| !c.is_empty()) {
                    let Some(i) = col2index(reg, col) else { bad() };
                    mask.set_index(i);
                }
                let opt = IterOpt { list_count_max: num(f[3]).unwrap_or(0) as u32, allow_no_attr: false, cursor: None };
                let name = String::from_utf8_lossy(f[1]).into_owned();
                match tags::list_untagged(l, &name, Some(opt), mask) {
                    Err(_) => {
                        let _ = writeln!(out, "untagged NULL");
                    }
                    Ok(mut it) => {
                        let _ = writeln!(out, "untagged ok");
                        let r = loop {
                            match it.next(l, s, numbers) {
                                Ok(Some((id, a))) => {
                                    let _ = writeln!(out, "entry {} {:X}/{:X}/{:X}", id2pk(&id), a.mask.std,
                                        a.mask.status, a.mask.sm_info);
                                }
                                Ok(None) => break lamplighter_listmgr::rc::DB_END_OF_LIST,
                                Err(e) => break e,
                            }
                        };
                        let _ = writeln!(out, "getnext rc={r}");
                    }
                }
            }
            b"discard" if n == 2 => {
                let Some(id) = parse_id(f[1]) else { bad() };
                let _ = writeln!(out, "discard rc={}", rc(remove::soft_remove_discard(l, &id)));
            }
            b"batch" | b"bupsert" if n >= 3 && n % 2 == 1 => {
                let mut ids = Vec::new();
                let mut attrs = Vec::new();
                for k in 0..(n - 1) / 2 {
                    let (Some(id), Some(a)) = (parse_id(f[1 + 2 * k]), parse_attrs(reg, numbers, f[2 + 2 * k])) else {
                        bad()
                    };
                    ids.push(id);
                    attrs.push(a);
                }
                let r = rc(write::batch_insert(l, s, &ids, &attrs, f[0][1] == b'u', numbers));
                let _ = writeln!(out, "{} rc={r}", String::from_utf8_lossy(f[0]));
            }
            op if n == 3 => {
                let (Some(id), Some(a)) = (parse_id(f[1]), parse_attrs(reg, numbers, f[2])) else { bad() };
                let r = match op {
                    b"insert" => write::insert(l, s, &id, &a, false, numbers),
                    b"upsert" => write::insert(l, s, &id, &a, true, numbers),
                    b"update" => write::update(l, s, &id, &a, numbers),
                    b"remove" => write::remove(l, &id, Some(&a), true),
                    b"unlink" => write::remove(l, &id, Some(&a), false),
                    b"softrm" => remove::soft_remove(l, s, &id, &a, numbers),
                    _ => bad(),
                };
                let _ = writeln!(out, "{} rc={}", String::from_utf8_lossy(op), rc(r));
            }
            _ => bad(),
        }
    }
    let _ = out.flush();
}
