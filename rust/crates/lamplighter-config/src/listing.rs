// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills

//! `lamplighter --list-policies`: every policy of a configuration, as JSON
//! (doc/BACKLOG.md, item 14a). Not in Robinhood.
//!
//! The configuration is loaded and checked as for `--test-syntax`. The
//! conditions and the text come from the parsed file, as the administrator
//! wrote them (the loaded ones are rewritten for the engine: wildcards,
//! units); what a setting resolves to (the action, the limits, modeguard's
//! masks) comes from the loaded configuration.
//!
//! Only these blocks are ever read: the policies' own (`define_policy`,
//! `<policy>_rules`, `<policy>_parameters`, `<policy>_trigger`), their
//! status managers' `<module>_config`, and the fileclasses. The database
//! settings, with their password, are in none of them.

use crate::access::{self, Kind};
use crate::cvt::eq_nocase;
use crate::load::Loaded;
use crate::policies::{Action, Params, SORT_DESC};
use crate::runcfg::{Threshold, TrigType, Trigger};
use crate::smcfg::SmConfig;
use crate::smi::SmConfigKind;
use crate::tree::{BoolExpr, Item, Op, Place, SetExpr};

/// The version of this output: raised if a field changes its meaning or
/// goes away (not when one is added).
pub const FORMAT: u64 = 1;

// --- JSON --------------------------------------------------------------------

enum Json {
    Null,
    Bool(bool),
    Int(u64),
    Float(f64),
    Str(Vec<u8>),
    List(Vec<Json>),
    Map(Vec<(String, Json)>),
}

fn text(s: &[u8]) -> Json {
    Json::Str(s.to_vec())
}

fn map(fields: Vec<(&str, Json)>) -> Json {
    Json::Map(fields.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn list<T>(items: &[T], f: impl Fn(&T) -> Json) -> Json {
    Json::List(items.iter().map(f).collect())
}

fn write_str(out: &mut String, s: &[u8]) {
    out.push('"');
    for c in String::from_utf8_lossy(s).chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

impl Json {
    fn write(&self, out: &mut String, depth: usize) {
        let newline = |out: &mut String, depth: usize| {
            out.push('\n');
            out.push_str(&"  ".repeat(depth));
        };
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Int(i) => out.push_str(&i.to_string()),
            // (JSON has no infinity or NaN)
            Json::Float(f) if f.is_finite() => out.push_str(&f.to_string()),
            Json::Float(_) => out.push_str("null"),
            Json::Str(s) => write_str(out, s),
            Json::List(v) if v.is_empty() => out.push_str("[]"),
            Json::Map(v) if v.is_empty() => out.push_str("{}"),
            Json::List(v) => {
                out.push('[');
                for (i, x) in v.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    newline(out, depth + 1);
                    x.write(out, depth + 1);
                }
                newline(out, depth);
                out.push(']');
            }
            Json::Map(v) => {
                out.push('{');
                for (i, (k, x)) in v.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    newline(out, depth + 1);
                    write_str(out, k.as_bytes());
                    out.push_str(": ");
                    x.write(out, depth + 1);
                }
                newline(out, depth);
                out.push('}');
            }
        }
    }
}

// --- configuration text ------------------------------------------------------

/// A value as the configuration would have it: quoted unless it is a plain
/// word.
fn value_text(out: &mut Vec<u8>, v: &[u8]) {
    let plain = !v.is_empty() && v.iter().all(|c| c.is_ascii_alphanumeric() || b"_./:%-".contains(c))
        && !v.starts_with(b"//");
    if plain {
        out.extend_from_slice(v);
        return;
    }
    out.push(b'"');
    for &c in v {
        if c == b'"' || c == b'\\' {
            out.push(b'\\');
        }
        out.push(c);
    }
    out.push(b'"');
}

fn args_text(out: &mut Vec<u8>, args: &Option<Vec<Vec<u8>>>) {
    let Some(a) = args.as_ref().filter(|a| !a.is_empty()) else { return };
    out.push(b'(');
    for (i, v) in a.iter().enumerate() {
        if i > 0 {
            out.extend_from_slice(b", ");
        }
        value_text(out, v);
    }
    out.push(b')');
}

fn op_text(op: Op) -> &'static str {
    match op {
        Op::Equal => "==",
        Op::Diff => "!=",
        Op::Gt => ">",
        Op::GtEq => ">=",
        Op::Lt => "<",
        Op::LtEq => "<=",
        Op::Cmd => "()",
    }
}

/// A boolean expression or a set, as a tree of "and", "or", "not" and
/// leaves: a chain of one operator is one node. (The syntax has no
/// precedence, so the text has parentheses wherever the operator changes.)
enum Tree<'a, L> {
    Leaf(&'a L),
    Not(Box<Tree<'a, L>>),
    And(Vec<Tree<'a, L>>),
    Or(Vec<Tree<'a, L>>),
}

fn chain<'a, L>(and: bool, a: Tree<'a, L>, b: Tree<'a, L>) -> Tree<'a, L> {
    let mut all = Vec::new();
    for t in [a, b] {
        match t {
            Tree::And(v) if and => all.extend(v),
            Tree::Or(v) if !and => all.extend(v),
            t => all.push(t),
        }
    }
    if and { Tree::And(all) } else { Tree::Or(all) }
}

fn expr_tree(e: &BoolExpr) -> Tree<'_, BoolExpr> {
    match e {
        BoolExpr::Condition { .. } => Tree::Leaf(e),
        BoolExpr::Not(a) => Tree::Not(Box::new(expr_tree(a))),
        BoolExpr::And(a, b) => chain(true, expr_tree(a), expr_tree(b)),
        BoolExpr::Or(a, b) => chain(false, expr_tree(a), expr_tree(b)),
    }
}

fn set_tree(s: &SetExpr) -> Tree<'_, SetExpr> {
    match s {
        SetExpr::Singleton(_) => Tree::Leaf(s),
        SetExpr::Not(a) => Tree::Not(Box::new(set_tree(a))),
        SetExpr::Inter(a, b) => chain(true, set_tree(a), set_tree(b)),
        SetExpr::Union(a, b) => chain(false, set_tree(a), set_tree(b)),
    }
}

/// What a leaf of an expression or of a set is
trait Leaf {
    const AND: &'static str;
    const OR: &'static str;
    fn text(&self, out: &mut Vec<u8>);
    fn json(&self) -> Json;
}

impl Leaf for BoolExpr {
    const AND: &'static str = " and ";
    const OR: &'static str = " or ";
    fn text(&self, out: &mut Vec<u8>) {
        let BoolExpr::Condition { name, op, value, args } = self else { return };
        out.extend_from_slice(name);
        if *op == Op::Cmd {
            out.push(b'(');
            value_text(out, value);
            out.push(b')');
        } else {
            out.extend_from_slice(format!(" {} ", op_text(*op)).as_bytes());
            value_text(out, value);
        }
        args_text(out, args);
    }
    fn json(&self) -> Json {
        let BoolExpr::Condition { name, op, value, args } = self else { return Json::Null };
        map(vec![("attr", text(name)), ("op", text(op_text(*op).as_bytes())), ("value", text(value)),
                 ("args", list(args.as_deref().unwrap_or(&[]), |a| text(a)))])
    }
}

impl Leaf for SetExpr {
    const AND: &'static str = " inter ";
    const OR: &'static str = " union ";
    fn text(&self, out: &mut Vec<u8>) {
        if let SetExpr::Singleton(n) = self {
            out.extend_from_slice(n);
        }
    }
    fn json(&self) -> Json {
        let SetExpr::Singleton(n) = self else { return Json::Null };
        map(vec![("fileclass", text(n))])
    }
}

impl<L: Leaf> Tree<'_, L> {
    fn text(&self, out: &mut Vec<u8>) {
        match self {
            Tree::Leaf(l) => l.text(out),
            Tree::Not(a) => {
                out.extend_from_slice(b"not (");
                a.text(out);
                out.push(b')');
            }
            Tree::And(v) | Tree::Or(v) => {
                let sep = if matches!(self, Tree::And(_)) { L::AND } else { L::OR };
                for (i, t) in v.iter().enumerate() {
                    if i > 0 {
                        out.extend_from_slice(sep.as_bytes());
                    }
                    if matches!(t, Tree::And(_) | Tree::Or(_)) {
                        out.push(b'(');
                        t.text(out);
                        out.push(b')');
                    } else {
                        t.text(out);
                    }
                }
            }
        }
    }

    fn json(&self) -> Json {
        match self {
            Tree::Leaf(l) => l.json(),
            Tree::Not(a) => map(vec![("not", a.json())]),
            Tree::And(v) => map(vec![("and", list(v, |t| t.json()))]),
            Tree::Or(v) => map(vec![("or", list(v, |t| t.json()))]),
        }
    }
}

/// A block in the configuration's syntax, its values as they were read
fn block_text(out: &mut Vec<u8>, item: &Item, indent: usize) {
    let pad = |out: &mut Vec<u8>| out.extend(std::iter::repeat(b' ').take(indent * 4));
    pad(out);
    match item {
        Item::Block { name, id, content, .. } => {
            out.extend_from_slice(name);
            if !id.is_empty() {
                out.push(b' ');
                out.extend_from_slice(id);
            }
            if content.is_empty() {
                out.extend_from_slice(b" { }\n");
                return;
            }
            out.extend_from_slice(b" {\n");
            for i in content {
                block_text(out, i, indent + 1);
            }
            pad(out);
            out.extend_from_slice(b"}\n");
        }
        Item::Affect { name, value, args, .. } => {
            out.extend_from_slice(name);
            out.extend_from_slice(b" = ");
            value_text(out, value);
            args_text(out, args);
            out.extend_from_slice(b";\n");
        }
        Item::BoolExpr { expr, .. } => {
            expr_tree(expr).text(out);
            out.push(b'\n');
        }
        Item::Set { set, .. } => {
            set_tree(set).text(out);
            out.push(b'\n');
        }
    }
}

// --- the listing -------------------------------------------------------------

fn place(p: &Place) -> Json {
    map(vec![("file", text(&p.file)), ("line", Json::Int(p.line as u64))])
}

/// A block's place and text
fn block(item: &Item) -> Json {
    let Item::Block { start, .. } = item else { return Json::Null };
    let mut t = Vec::new();
    block_text(&mut t, item, 0);
    map(vec![("at", place(start)), ("text", Json::Str(t))])
}

fn is_block(item: &Item, name: &[u8]) -> bool {
    access::kind(item) == Kind::Block && access::name(item).is_some_and(|n| eq_nocase(n, name))
}

fn find<'a>(items: &'a [Item], name: &[u8]) -> Option<&'a Item> {
    items.iter().find(|i| is_block(i, name))
}

/// A setting's value and arguments
fn setting<'a>(blk: Option<&'a Item>, name: &[u8]) -> Option<&'a [u8]> {
    access::content(blk?).iter().find_map(|i| {
        access::key_value(i).filter(|(n, _, _)| eq_nocase(n, name)).map(|(_, v, _)| v)
    })
}

/// The condition in a block (`scope { ... }`, `condition { ... }`,
/// `definition { ... }`, `ignore { ... }`)
fn condition(blk: &Item) -> Json {
    match access::content(blk).first() {
        Some(Item::BoolExpr { expr, .. }) => expr_tree(expr).json(),
        Some(Item::Set { set, .. }) => set_tree(set).json(),
        _ => Json::Null,
    }
}

/// `name { condition }`, or `name = all` / `name = true` (null: no limit)
fn named_condition(parent: &Item, name: &[u8]) -> Json {
    find(access::content(parent), name).map_or(Json::Null, condition)
}

fn params(p: &Params) -> Json {
    Json::Map(p.iter().map(|(k, v)| (String::from_utf8_lossy(k).into_owned(), text(v))).collect())
}

fn action(a: &Action) -> Json {
    let (kind, name, command) = match a {
        Action::Unset => return Json::Null,
        Action::None => ("none", Json::Null, Json::Null),
        Action::Function(f) => ("function", text(f), Json::Null),
        Action::Command(argv) => ("command", Json::Null, command(argv)),
    };
    map(vec![("kind", text(kind.as_bytes())), ("function", name), ("command", command)])
}

fn command(argv: &[Vec<u8>]) -> Json {
    list(argv, |a| text(a))
}

fn threshold(t: &Threshold) -> Json {
    let (unit, value) = match *t {
        Threshold::Pct(v) => ("percent", Json::Float(v)),
        Threshold::Vol(v) => ("bytes", Json::Int(v)),
        Threshold::Count(v) => ("entries", Json::Int(v)),
        Threshold::CntPct(v) => ("percent_of_inodes", Json::Float(v)),
    };
    map(vec![("unit", text(unit.as_bytes())), ("value", value)])
}

fn trigger(t: &Trigger) -> Json {
    let usage = t.trigger_type == TrigType::Condition;
    let level = |x: &Threshold| if usage { threshold(x) } else { Json::Null };
    map(vec![("on", text(t.name().as_bytes())), ("only", list(&t.list, |x| text(x))),
             ("high", level(&t.hw)), ("low", level(&t.lw)),
             ("check_interval", Json::Int(t.check_interval as u64)),
             ("max_action_count", Json::Int(t.max_action_nbr as u64)),
             ("max_action_volume", Json::Int(t.max_action_vol))])
}

/// The fileclasses' blocks: at the top, and in `Filesets` sections
fn fileclass_blocks(items: &[Item]) -> Vec<&Item> {
    let mut out = Vec::new();
    for i in items {
        if is_block(i, b"FileClass") {
            out.push(i);
        } else if is_block(i, b"Filesets") {
            out.extend(access::content(i).iter().filter(|s| is_block(s, b"FileClass")));
        }
    }
    out
}

/// The policies and fileclasses of a configuration loaded with every
/// module and LoadOptions::keep_items.
pub fn policies(l: &Loaded, version: &str) -> String {
    let items = l.items.as_deref().unwrap_or(&[]);
    let no_policies = Default::default();
    let pols = l.policies.as_ref().unwrap_or(&no_policies);
    let definitions: Vec<&Item> = items.iter().filter(|i| is_block(i, b"define_policy")).collect();
    let mut out = Vec::new();
    for (i, p) in pols.policy_list.iter().enumerate() {
        let named = |suffix: &str| find(items, &crate::cat!(p.name, suffix));
        // (both in the file's order)
        let Some(def) = definitions.get(i) else { continue };
        let rules = named("_rules").or_else(|| named("_policies"));
        let parameters = named("_parameters");
        let trigger_name = crate::cat!(p.name, b"_trigger");
        let run = l.runcfg.as_ref().and_then(|r| r.get(i));
        let smi = p.status_mgr.map(|s| (&l.registry.instances[s as usize], l.smi.as_ref().and_then(|c| c.get(s as usize))));

        let in_rules = rules.map_or(&[][..], access::content);
        let rule_blocks = in_rules.iter().filter(|b| is_block(b, b"rule") || is_block(b, b"policy"));
        let class = |f: &usize| text(&pols.filesets[*f].id);
        let rule_list = rule_blocks.zip(&p.rules).map(|(b, r)| map(vec![
            ("name", text(&r.id)), ("fileclasses", list(&r.targets, class)),
            ("condition", named_condition(b, b"condition")),
            // null: the policy's own action
            ("action", action(&r.action)), ("action_params", params(&r.params)),
        ])).collect();
        let ignored = in_rules.iter().filter(|b| is_block(b, b"ignore")).map(condition).collect();

        // the policy's blocks, in the order they are read
        let mut blocks = vec![block(def)];
        blocks.extend(rules.map(block));
        blocks.extend(parameters.map(block));
        blocks.extend(items.iter().filter(|b| is_block(b, &trigger_name)).map(block));
        if let Some((s, _)) = smi.filter(|(s, _)| s.sm.config != SmConfigKind::None) {
            blocks.extend(find(items, format!("{}_config", s.sm.name).as_bytes()).map(block));
        }
        let modeguard = match smi {
            Some((_, Some(SmConfig::Modeguard(c)))) => map(vec![
                ("set_mask", text(format!("{:04o}", c.set_mask).as_bytes())),
                ("clear_mask", text(format!("{:04o}", c.clear_mask).as_bytes())),
                // the default set_mask is for directories only
                ("set_directories_only", Json::Bool(!c.set_given)),
            ]),
            _ => Json::Null,
        };
        let sort = setting(parameters, b"lru_sort_attr").or_else(|| setting(Some(def), b"default_lru_sort_attr"));
        let Item::Block { start, .. } = def else { continue };
        let mut fields = vec![
            ("name", text(&p.name)),
            ("at", place(start)),
            ("status_manager", smi.map_or(Json::Null, |(s, _)| text(s.sm.name.as_bytes()))),
            ("implements", p.implements.as_ref().map_or(Json::Null, |x| text(x))),
            // null: every entry
            ("scope", named_condition(def, b"scope")),
            ("modeguard", modeguard),
            ("ignore", Json::List(ignored)),
            ("ignore_fileclasses", list(&p.ignore_list, class)),
            ("rules", Json::List(rule_list)),
            ("sort_by", sort.map_or(Json::Null, text)),
        ];
        if let Some(r) = run {
            fields.extend([
                ("sort_descending", Json::Bool(r.lru_sort_order == SORT_DESC)),
                ("action", action(&r.action)),
                ("action_params", params(&r.action_params)),
                ("triggers", list(&r.triggers, trigger)),
                ("max_action_count", Json::Int(r.max_action_nbr as u64)),
                ("max_action_volume", Json::Int(r.max_action_vol)),
                ("schedulers", list(&r.schedulers, |(n, _)| text(n))),
                ("pre_run_command", r.pre_run_command.as_deref().map_or(Json::Null, command)),
                ("post_run_command", r.post_run_command.as_deref().map_or(Json::Null, command)),
            ]);
        }
        fields.push(("blocks", Json::List(blocks)));
        out.push(map(fields));
    }
    let classes = fileclass_blocks(items).into_iter().map(|b| map(vec![
        ("name", text(access::block_id(b).unwrap_or(b""))),
        ("definition", named_condition(b, b"definition")),
        ("block", block(b)),
    ])).collect();
    let mut s = String::new();
    map(vec![
        ("format", Json::Int(FORMAT)),
        ("version", text(version.as_bytes())),
        ("fs_path", l.global.as_ref().map_or(Json::Null, |g| text(&g.fs_path))),
        ("policies", Json::List(out)),
        ("fileclasses", Json::List(classes)),
    ]).write(&mut s, 0);
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load::{load_with, LoadOptions};

    const MAIN: &str = r#"General { fs_path = /tmp; fs_type = tmpfs; }
ListManager { MySQL { server = db1; db = x; user = y; password = "SECRET-PW"; } }
%include "defs.inc"
FileClass old { definition { tree == "/tmp/a b" and (size > 1GB or name == "*.o?") } }
FileClass scratch { definition { tree == "/tmp/s" } }
Filesets { FileClass both { definition { old union not scratch } } }

modeguard_rules {
    ignore { owner == root }
    ignore_fileclass = old;
    rule default
    {
        condition { modeguard.status != ok and last_mod > 1d }
    }
}
modeguard_config { clear_mask = "0002"; }
modeguard_parameters { max_action_count = 10; lru_sort_attr = size(desc); }
modeguard_trigger { trigger_on = scheduled; check_interval = 1h; }
"#;
    const DEFS: &str = r#"# the definitions
define_policy modeguard {
    status_manager = modeguard;
    scope { type == file }
    default_action = modeguard.enforce_mode;
    default_lru_sort_attr = last_mod;
}
define_policy clean {
    status_manager = none;
    scope = all;
    default_action = cmd("rm -f '{path}' \"a\\b\"");
    default_lru_sort_attr = none;
}
clean_trigger { trigger_on = global_usage; high_threshold_pct = 80%; low_threshold_pct = 75.5%; check_interval = 5min; }
"#;

    fn load(name: &str, main: &str) -> Loaded {
        let dir = std::env::temp_dir().join(format!("lamplighter-listing-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("main.conf"), main).unwrap();
        std::fs::write(dir.join("defs.inc"), DEFS).unwrap();
        let path = dir.join("main.conf");
        let opts = LoadOptions { keep_items: true, ..Default::default() };
        let l = load_with(path.to_str().unwrap().as_bytes(), &["global", "log", "updt", "lmgr", "policies", "smi", "runcfg"], &opts);
        std::fs::remove_dir_all(&dir).unwrap();
        match l {
            Ok(l) => l,
            Err(e) => panic!("{}", String::from_utf8_lossy(&e.0)),
        }
    }

    /// The listing on one line, without the indentation
    fn listing(l: &Loaded) -> String {
        policies(l, "1.2.3").lines().map(|x| x.trim_start()).collect::<Vec<_>>().join("").replace(",\"", ", \"")
    }

    #[test]
    fn lists_what_is_configured() {
        let s = listing(&load("full", MAIN));
        let has = |x: &str| assert!(s.contains(x), "{x}\nnot in\n{s}");
        has(r#""format": 1, "version": "1.2.3", "fs_path": "/tmp""#);
        // where each block starts, in its own file
        has(r#"defs.inc", "line": 2}, "status_manager": "modeguard""#);
        has(r#"main.conf", "line": 8}, "text": "modeguard_rules {"#);
        // modeguard's default set_mask: directories only
        has(r#""set_mask": "2000", "clear_mask": "0002", "set_directories_only": true"#);
        has(r#""ignore": [{"attr": "owner", "op": "==", "value": "root", "args": []}], "ignore_fileclasses": ["old"]"#);
        has(r#""condition": {"and": [{"attr": "modeguard.status", "op": "!=", "value": "ok", "args": []},{"attr": "last_mod", "op": ">", "value": "1d", "args": []}]}"#);
        has(r#""sort_by": "size", "sort_descending": true"#);
        has(r#""on": "scheduled", "only": [], "high": null, "low": null, "check_interval": 3600"#);
        has(r#""max_action_count": 10"#);
        // a policy with no rules, on everything, with a command
        has(r#""name": "clean""#);
        has(r#""scope": null"#);
        has(r#""kind": "command", "function": null, "command": ["rm", "-f", "{path}", "a\\b"]"#);
        has(r#""on": "global_usage", "only": [], "high": {"unit": "percent", "value": 80}, "low": {"unit": "percent", "value": 75.5}"#);
        // sets of fileclasses, inside a Filesets section too
        has(r#""name": "both", "definition": {"or": [{"fileclass": "old"},{"not": {"fileclass": "scratch"}}]}"#);
    }

    #[test]
    fn no_database_settings() {
        let s = policies(&load("secret", MAIN), "1");
        for x in ["SECRET-PW", "ListManager", "MySQL", "db1"] {
            assert!(!s.contains(x), "{x}");
        }
    }

    /// The text of the blocks, read again, is the same configuration.
    #[test]
    fn text_reads_back() {
        for src in [MAIN.replace("%include \"defs.inc\"", ""), DEFS.to_string()] {
            let parse = |s: &[u8]| crate::parse_bytes(b"x.conf", s.to_vec()).result.unwrap();
            let items = parse(src.as_bytes());
            let mut t = Vec::new();
            for i in &items {
                block_text(&mut t, i, 0);
            }
            let again = parse(&t);
            // (chains group to the right in both)
            assert_eq!(String::from_utf8(crate::c_print(&again)).unwrap(), String::from_utf8(crate::c_print(&items)).unwrap());
        }
    }

    #[test]
    fn json_strings() {
        let mut s = String::new();
        write_str(&mut s, b"a\"b\\c\n\x01\xff");
        assert_eq!(s, "\"a\\\"b\\\\c\\n\\u0001\u{fffd}\"");
    }
}
