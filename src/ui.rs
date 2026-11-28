//! The connections, as the tool shows them: a list (`ui_connections`) with keys, the form that makes or changes one (`ui_new`, `ui_edit`),
//! and the calls behind them. Everything is instructions for the tool — `menu`, `form`, `confirm`, `notify`, `go`, `leave`, `reconfigure`;
//! the tool knows nothing of connections. The connections live in the plugin's shared settings file ([`crate::sites`]).

use crate::{engine, sites};
use serde_json::{Map, Value, json};
use std::path::PathBuf;

type Ans = Result<Value, String>;

/// The kinds of connection the form offers, in plain words: (what it is, engine, how a mount is made).
const TYPES: [(&str, &str, &str); 6] = [
    ("SFTP — a server you log in to with SSH (most servers)", "sftp", ""),
    ("FTP — an older file server", "ftp", ""),
    ("Cloud or other — a remote made with `rclone config` (Google Drive, S3, WebDAV …)", "rclone", ""),
    ("A server opened as a folder — with sshfs", "mount", "sshfs"),
    ("An rclone remote opened as a folder", "mount", "rclone"),
    ("Something mounted with a command of my own", "mount", ""),
];

/// Where a field's suggestions come from.
#[derive(Clone, Copy, PartialEq)]
enum Pick {
    No,
    Hosts,
    Keys,
    Remotes,
}

/// The fields of a kind: (key, label, where suggestions come from, hint).
fn fields_of(ty: usize) -> Vec<(&'static str, &'static str, Pick, &'static str)> {
    match ty {
        0 => vec![
            ("host", "Server", Pick::Hosts, "its address, or a name from ~/.ssh/config"),
            ("port", "Port", Pick::No, "22"),
            ("user", "User name", Pick::No, "your user name on the server"),
            ("key", "Key file", Pick::Keys, "none: the ssh-agent, or the password it asks for"),
            ("path", "Start in", Pick::No, "~ is your home folder"),
        ],
        1 => vec![
            ("host", "Server", Pick::No, "e.g. ftp.example.org"),
            ("port", "Port", Pick::No, "21"),
            ("user", "User name", Pick::No, "empty: anonymous"),
            ("path", "Start in", Pick::No, "/"),
        ],
        2 => vec![("remote", "Remote", Pick::Remotes, "one made with `rclone config`"), ("path", "Start in", Pick::No, "empty: its top")],
        3 => vec![
            ("host", "Server", Pick::Hosts, "its address, or a name from ~/.ssh/config"),
            ("user", "User name", Pick::No, "your user name on the server"),
            ("port", "Port", Pick::No, "22"),
            ("key", "Key file", Pick::Keys, "none: the ssh-agent"),
            ("folder", "Open folder", Pick::No, "empty: your home folder on the server"),
        ],
        4 => vec![("remote", "Remote", Pick::Remotes, "one made with `rclone config`"), ("folder", "Open folder", Pick::No, "empty: its top")],
        _ => {
            vec![("mount", "Mount command", Pick::No, "e.g. sshfs me@host: {mnt}"), ("root", "Mounted on", Pick::No, "or: the folder it is mounted on already")]
        }
    }
}

fn root() -> PathBuf {
    lvim_fuzzy_plugin::default_root()
}

/// The connections as they are now: the file's, then the rclone remotes that are not in it.
fn all_remotes() -> Vec<Value> {
    let r = root();
    let mut v: Vec<Value> = Vec::new();
    for name in sites::names(&r) {
        let def = Value::Object(sites::load(&r, &name).unwrap_or_default());
        let who = match (def["user"].as_str(), def["host"].as_str()) {
            (Some(u), Some(h)) => format!("{u}@{h}"),
            (None, Some(h)) => h.to_string(),
            _ => def["remote"].as_str().or(def["root"].as_str()).unwrap_or("").to_string(),
        };
        v.push(json!({"name": name, "engine": def["engine"].as_str().unwrap_or("rclone"), "detail": who, "path": def["path"].as_str(), "own": true}));
    }
    for name in engine::rclone_remotes() {
        if !v.iter().any(|x| x["name"] == name.as_str()) {
            v.push(json!({"name": name, "engine": "rclone", "detail": "", "own": false}));
        }
    }
    v
}

/// Where a connection starts: its own start path, else an rclone remote at its top, an sftp one at the home directory, the rest at `/`.
fn start_of(r: &Value) -> String {
    r["path"].as_str().map(str::to_string).unwrap_or_else(|| match r["engine"].as_str().unwrap_or("") {
        "rclone" => String::new(),
        "sftp" => "~".to_string(),
        _ => "/".to_string(),
    })
}

fn notify(level: &str, text: &str) -> Value {
    json!({"op": "notify", "level": level, "title": "remote", "text": text})
}

fn engine_colour(e: &str) -> &'static str {
    match e {
        "sftp" => "green",
        "ftp" => "yellow",
        "rclone" => "cyan",
        _ => "purple",
    }
}

/// The list of connections: ● connected (a panel is on it), ○ not. Enter connects (or disconnects), `e` changes, `d` deletes.
fn connections(ctx: &Value) -> Ans {
    let on: Vec<String> = ctx["places"].as_array().map(|a| a.iter().filter_map(|p| p["remote"].as_str().map(str::to_string)).collect()).unwrap_or_default();
    let list = all_remotes();
    if list.is_empty() {
        return Ok(
            json!([{"op": "text", "title": "No remote connections", "text": "`r a` makes one here (SFTP, FTP, an rclone remote, a mount).\nThe remotes of `rclone config` are listed too."}]),
        );
    }
    let items: Vec<Value> = list
        .iter()
        .map(|r| {
            let name = r["name"].as_str().unwrap_or("");
            let connected = on.iter().any(|n| n == name);
            let mut keys = vec![];
            if r["own"].as_bool().unwrap_or(false) {
                keys.push(json!({"key": "e", "label": "change", "call": "ui_edit_form"}));
                keys.push(json!({"key": "d", "label": "delete", "call": "ui_delete_do", "confirm": "Delete this connection from the settings?"}));
            }
            json!({
                "label": format!("{name} {} {}", r["engine"].as_str().unwrap_or(""), r["detail"].as_str().unwrap_or("")),
                "call": if connected { "ui_disconnect" } else { "ui_connect" }, "arg": name, "enter": if connected { "disconnect" } else { "connect" },
                "keys": keys,
                "cells": [[if connected { "●" } else { "○" }, if connected { "green" } else { "comment" }], [name, ""], [r["engine"].as_str().unwrap_or(""), engine_colour(r["engine"].as_str().unwrap_or(""))], [r["detail"].as_str().unwrap_or(""), "comment"]],
            })
        })
        .collect();
    Ok(json!([{"op": "menu", "title": "Remote connections", "items": items}]))
}

/// The form: the name, the kind, and the fields of each kind (every entry says which kinds it is for).
fn form(values: &Map<String, Value>, locked: bool, note: &str) -> Value {
    let (hosts, keys, remotes) = (sites::ssh_hosts(), sites::ssh_keys(), engine::rclone_remotes());
    let mut fields = vec![
        json!({"id": "name", "label": "Name", "kind": "text", "hint": "letters, digits, - _ . @", "locked": locked}),
        json!({"id": "type", "label": "Kind", "kind": "choice", "options": TYPES.iter().enumerate().map(|(i, t)| json!({"value": i.to_string(), "label": t.0})).collect::<Vec<_>>()}),
    ];
    for ty in 0..TYPES.len() {
        for (id, label, pick, hint) in fields_of(ty) {
            let mut f = json!({"id": id, "label": label, "kind": "text", "hint": hint, "when": {"type": [ty.to_string()]}});
            match pick {
                Pick::Hosts => {
                    f["suggest"] = json!(hosts.iter().map(|h| json!({"shown": h, "value": h})).collect::<Vec<_>>());
                    f["suggest_empty"] = json!("~/.ssh/config has no hosts: type the server's address");
                }
                Pick::Keys => {
                    let mut s = vec![json!({"shown": "none — the ssh-agent or a password", "value": ""})];
                    s.extend(keys.iter().map(|k| json!({"shown": k, "value": k})));
                    f["suggest"] = json!(s);
                }
                Pick::Remotes => {
                    f["suggest"] = json!(remotes.iter().map(|h| json!({"shown": h, "value": h})).collect::<Vec<_>>());
                    f["suggest_empty"] = json!("rclone has no remotes yet: run `rclone config` in a terminal to make one");
                }
                Pick::No => {}
            }
            fields.push(f);
        }
    }
    json!({
        "op": "form",
        "title": if locked { format!("Connection · {}", values.get("name").and_then(Value::as_str).unwrap_or("")) } else { "New connection".to_string() },
        "fields": fields, "values": values, "then": "ui_save", "data": json!({"locked": locked}).to_string(), "note": note,
    })
}

/// The values of a site in the file, as the form has them (the kind found from `engine` and `via`).
fn values_of(name: &str, m: &Map<String, Value>) -> Map<String, Value> {
    let get = |k: &str| m.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let (engine, via) = (get("engine"), get("via"));
    let ty = TYPES.iter().position(|(_, e, v)| *e == engine && (*v == via || (v.is_empty() && !["sshfs", "rclone"].contains(&via.as_str())))).unwrap_or(0);
    let mut vals = Map::new();
    vals.insert("name".into(), name.into());
    vals.insert("type".into(), ty.to_string().into());
    for (k, v) in m {
        vals.insert(
            k.clone(),
            match v {
                Value::String(s) => Value::String(s.clone()),
                other => Value::String(other.to_string()),
            },
        );
    }
    vals
}

/// OK in the form: check, write the connection into the settings file, the plugin reads it again, and the list of connections opens.
fn save(ctx: &Value) -> Ans {
    let vals: Map<String, Value> = serde_json::from_str(ctx["arg"].as_str().unwrap_or("{}")).unwrap_or_default();
    let locked = serde_json::from_str::<Value>(ctx["data"].as_str().unwrap_or("{}")).ok().and_then(|d| d["locked"].as_bool()).unwrap_or(false);
    let again = |note: &str| Ok(json!([form(&vals, locked, note)]));
    let s = |k: &str| vals.get(k).and_then(Value::as_str).map(str::trim).unwrap_or("").to_string();
    let name = s("name");
    if !sites::valid_name(&name) {
        return again("give it a name: letters, digits, - _ . @");
    }
    let r = root();
    if !locked && sites::load(&r, &name).is_some() {
        return again(&format!("`{name}` is a connection already (change it with `r e`)"));
    }
    let ty: usize = s("type").parse().unwrap_or(0).min(TYPES.len() - 1);
    let (_, engine, via) = TYPES[ty];
    let mut m = Map::new();
    m.insert("engine".into(), engine.into());
    if !via.is_empty() {
        m.insert("via".into(), via.into());
    }
    for (key, ..) in fields_of(ty) {
        let v = s(key);
        if v.is_empty() {
            continue;
        }
        if key == "port" {
            match v.parse::<i64>() {
                Ok(p) => m.insert(key.into(), p.into()),
                Err(_) => return again("the port is a number"),
            };
        } else {
            m.insert(key.to_string(), v.into());
        }
    }
    let need = match (engine, via) {
        ("sftp", _) | ("ftp", _) | ("mount", "sshfs") => Some(("host", "the server")),
        ("rclone", _) | ("mount", "rclone") => Some(("remote", "the remote")),
        _ => None,
    };
    if let Some((k, what)) = need
        && !m.contains_key(k)
    {
        return again(&format!("{what} is needed"));
    }
    if engine == "mount" && via.is_empty() && !m.contains_key("mount") && !m.contains_key("root") {
        return again("a mount command, or the folder it is mounted on already, is needed");
    }
    if let Err(e) = sites::save(&r, &name, &m) {
        return again(&e);
    }
    let mut out = vec![json!({"op": "reconfigure"}), notify("success", &format!("{name} saved in {}", sites::file(&r).display()))];
    if let Ok(Value::Array(menu)) = connections(&json!({})) {
        out.extend(menu);
    }
    Ok(Value::Array(out))
}

/// The list of connections to pick from, for a button that does one thing to one of them.
fn pick(title: &str, call: &str, verb: &str) -> Ans {
    let items: Vec<Value> = all_remotes()
        .iter()
        .filter(|r| r["own"].as_bool().unwrap_or(false))
        .map(|r| {
            let name = r["name"].as_str().unwrap_or("");
            json!({
                "label": format!("{name} {}", r["detail"].as_str().unwrap_or("")), "call": call, "arg": name, "enter": verb,
                "cells": [[name, ""], [r["engine"].as_str().unwrap_or(""), engine_colour(r["engine"].as_str().unwrap_or(""))], [r["detail"].as_str().unwrap_or(""), "comment"]],
            })
        })
        .collect();
    if items.is_empty() {
        return Ok(json!([notify("info", "no connection of yours yet: `r a` makes one (the rclone ones are changed with `rclone config`)")]));
    }
    Ok(json!([{"op": "menu", "title": title, "items": items}]))
}

/// The answer to a button's call, `None` when the call is not one of these.
pub fn answer(call: &str, ctx: &Value) -> Option<Ans> {
    let arg = ctx["arg"].as_str().unwrap_or("");
    Some(match call {
        "ui_connections" => connections(ctx),
        "ui_connect" => match all_remotes().into_iter().find(|r| r["name"] == arg) {
            Some(r) => Ok(json!([{"op": "go", "remote": arg, "path": start_of(&r)}])),
            None => Err(format!("no connection `{arg}`")),
        },
        "ui_disconnect" => engine::disconnect(arg, &ctx["config"]).map(|_| json!([{"op": "leave", "remote": arg}, notify("info", &format!("disconnected from {arg}"))])),
        "ui_new" => {
            let mut v = Map::new();
            v.insert("type".into(), "0".into());
            Ok(json!([form(&v, false, "")]))
        }
        "ui_edit" => pick("Change a connection", "ui_edit_form", "change"),
        "ui_edit_form" => match sites::load(&root(), arg) {
            Some(m) => Ok(json!([form(&values_of(arg, &m), true, "")])),
            None => Err(format!("{arg} is not in the settings file of the plugin (it comes from rclone or from a config): change it there")),
        },
        "ui_save" => save(ctx),
        "ui_delete" => pick("Delete a connection", "ui_delete_ask", "delete"),
        "ui_delete_ask" => Ok(json!([{"op": "confirm", "title": "Delete a connection", "text": format!("Delete the connection `{arg}` from the settings?"), "then": "ui_delete_do", "data": arg}])),
        "ui_delete_do" => sites::delete(&root(), arg).map(|had| {
            json!([{"op": "leave", "remote": arg}, {"op": "reconfigure"}, notify(if had { "success" } else { "warn" }, &if had { format!("{arg} deleted") } else { format!("{arg} is not in the settings file") })])
        }),
        _ => return None,
    })
}
