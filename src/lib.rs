//! lvim-fuzzy-plugin-remote: a PROCESS plugin (JSON lines on stdin / stdout) that makes the files of another machine, a
//! cloud or a mount look like directories. It answers the calls of the tools (lvc, lfz, the Neovim picker, lvim-files);
//! the tool draws. WHICH ENGINE serves a remote is this plugin's configuration (see `plugin.toml` and
//! [`engine`]); the transfers of whole files and trees are the stand-alone command `xfer` ([`xfer`]), which a tool
//! runs as a job of its own (progress as JSON lines, cancelled by a signal).
//!
//! The call's context: `{ "call": "list", "remote": "work", "path": "/srv", "config": { … } }`; `config` is the plugin's
//! settings merged from its defaults, the shared override file and the asking tool's own override. The answers (one
//! instruction in an array):
//!
//! | call | context | answer |
//! |---|---|---|
//! | `remotes` | — | `{"op":"remotes","remotes":[{"name","engine"}]}` |
//! | `list` | `remote`, `path` | `{"op":"list","entries":[{"name","dir","size","mtime","mode"?,"uid"?,"gid"?,"link"?}]}` |
//! | `stat` | `remote`, `path` | `{"op":"stat","entry":{…}\|null}` |
//! | `mkdir` | `remote`, `path` | `{"op":"done"}` |
//! | `rm` | `remote`, `path`, `dir` | `{"op":"done"}` |
//! | `mv` | `remote`, `path`, `to` | `{"op":"done"}` |
//! | `cat` | `remote`, `path`, `limit` | `{"op":"cat","text":"…"}` (lossy UTF-8) |
//! | `disconnect` | `remote` | `{"op":"done"}` — the connection is closed, a mount made here is unmounted |
//!
//! A failed call is an error answer (the text of the error).

pub mod askpass;
pub mod engine;
pub mod ftp;
pub mod sftp;
pub mod sites;
pub mod ui;

use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use serde_json::{Value, json};

use engine::{Way, backend, rclone_remotes};

/// The calls that are being answered (their ids), and how many of them wait for a person: a call that waits (a passphrase prompt) is not
/// given up on, and the host is told to wait too.
static IDS: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static WAITING: AtomicUsize = AtomicUsize::new(0);

/// Held while the plugin waits for a person: the calls in flight do not time out (the host is told, `{"id":N,"keepalive":SECS}`).
pub struct Waiting;

/// The plugin is going to wait for a person (a passphrase prompt): tell the host to give the calls in flight more time.
pub fn waiting() -> Waiting {
    WAITING.fetch_add(1, Ordering::SeqCst);
    if let Ok(ids) = IDS.lock() {
        for id in ids.iter() {
            println!("{}", json!({"id": id, "keepalive": 300}));
        }
    }
    Waiting
}

impl Drop for Waiting {
    fn drop(&mut self) {
        WAITING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The plugin's loop: JSON lines on stdin, answers on stdout. Calls run side by side (two panels listing at once), each
/// with its own time limit (`config.timeout`, seconds). Returns when stdin closes or a `quit` event comes.
pub fn run() {
    let out = Arc::new(Mutex::new(std::io::stdout()));
    // the calls not answered yet: the loop does not leave before they are
    let inflight = Arc::new(AtomicUsize::new(0));
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let Ok(req) = serde_json::from_str::<Value>(&line) else { continue };
        match req["method"].as_str() {
            Some("call") => {
                let id = req["id"].clone();
                let params = req["params"].clone();
                // a call may ask for more time (a walk of a whole server): `timeout` of the call, else the settings' (seconds)
                let limit = Duration::from_secs(params["timeout"].as_u64().or(params["config"]["timeout"].as_u64()).unwrap_or(9).clamp(1, 3600));
                let (tx, rx) = mpsc::channel();
                if let Ok(mut ids) = IDS.lock() {
                    ids.push(id.clone());
                }
                std::thread::spawn(move || {
                    let _ = tx.send(answer(&params));
                });
                let out = out.clone();
                inflight.fetch_add(1, Ordering::SeqCst);
                let inflight = inflight.clone();
                std::thread::spawn(move || {
                    // the time limit does not run while a person is being waited for (a passphrase prompt)
                    let start = std::time::Instant::now();
                    let mut told = std::time::Instant::now();
                    let got = loop {
                        match rx.recv_timeout(Duration::from_millis(100)) {
                            Ok(v) => break Some(v),
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                // a call that runs longer than the host's own limit (10 s) is alive, not stuck: the host is told every few
                                // seconds, so it does not stop the whole plugin (and every connection it keeps) for one slow listing
                                if told.elapsed() >= Duration::from_secs(4) {
                                    println!("{}", json!({"id": id, "keepalive": 15}));
                                    told = std::time::Instant::now();
                                }
                                if start.elapsed() >= limit && WAITING.load(Ordering::SeqCst) == 0 {
                                    break None;
                                }
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => break Some(Err("the call ended without an answer".to_string())),
                        }
                    };
                    if let Ok(mut ids) = IDS.lock()
                        && let Some(at) = ids.iter().position(|x| *x == id)
                    {
                        ids.remove(at);
                    }
                    let reply = match got {
                        // one instruction, or a list of them (the tool's buttons answer with a list)
                        Some(Ok(ins)) => json!({"id": id, "result": if ins.is_array() { ins } else { json!([ins]) }}),
                        Some(Err(e)) => json!({"id": id, "error": e}),
                        // a hung engine (a dead mount, a stalled network): the tool is told, the call is left behind
                        None => json!({"id": id, "error": format!("no answer in {} s", limit.as_secs())}),
                    };
                    if let Ok(mut o) = out.lock() {
                        let _ = writeln!(o, "{reply}");
                        let _ = o.flush();
                    }
                    inflight.fetch_sub(1, Ordering::SeqCst);
                });
            }
            Some("event") if req["params"]["event"] == "quit" => break,
            _ => {}
        }
    }
    // stdin is closed or told to quit: what is being answered is still answered (for a little while)
    let until = std::time::Instant::now() + Duration::from_secs(20);
    while inflight.load(Ordering::SeqCst) > 0 && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn text<'a>(ctx: &'a Value, key: &str) -> Result<&'a str, String> {
    ctx[key].as_str().ok_or_else(|| format!("no `{key}`"))
}

/// The passwords typed this session, by remote: a login that was refused asks once (through the prompt the machine has) and is tried again.
fn passwords() -> &'static Mutex<std::collections::HashMap<String, String>> {
    static P: std::sync::OnceLock<Mutex<std::collections::HashMap<String, String>>> = std::sync::OnceLock::new();
    P.get_or_init(Default::default)
}

/// The settings with the password typed for `remote` (if any) in its entry.
fn with_password(cfg: &Value, remote: &str) -> Value {
    let mut c = cfg.clone();
    if let Some(pw) = passwords().lock().ok().and_then(|m| m.get(remote).cloned()) {
        if !c["remotes"].is_object() {
            c["remotes"] = json!({});
        }
        if !c["remotes"][remote].is_object() {
            c["remotes"][remote] = json!({});
        }
        c["remotes"][remote]["password"] = json!(pw);
    }
    c
}

/// The settings with every password typed so far (for a transfer, which runs as a program of its own).
fn with_all_passwords(cfg: &Value) -> Value {
    let names: Vec<String> = passwords().lock().map(|m| m.keys().cloned().collect()).unwrap_or_default();
    names.iter().fold(cfg.clone(), |c, n| with_password(&c, n))
}

/// The answer to one call: a login that is refused (and no password typed for it yet) asks for the password and tries once more.
pub fn answer(ctx: &Value) -> Result<Value, String> {
    let r = answer_once(ctx);
    if let (Err(e), Some(remote)) = (&r, ctx["remote"].as_str()) {
        let login = e.contains("authentication failed") || e.contains("login as");
        let known = passwords().lock().is_ok_and(|m| m.contains_key(remote));
        if login && !known {
            let got = {
                let _w = waiting();
                lvim_fuzzy_plugin::askpass::ask(&ctx["config"]["remotes"][remote], &format!("lvim — {remote}"), &format!("Password for {remote}"))
            };
            if let Ok(pw) = got.map(|p| p.trim_end().to_string()).and_then(|p| if p.is_empty() { Err("empty".to_string()) } else { Ok(p) }) {
                if let Ok(mut m) = passwords().lock() {
                    m.insert(remote.to_string(), pw);
                }
                return answer_once(ctx);
            }
        }
    }
    r
}

fn answer_once(ctx: &Value) -> Result<Value, String> {
    let call = ctx["call"].as_str().unwrap_or("");
    if let Some(a) = ui::answer(call, ctx) {
        return a;
    }
    let cfg = &ctx["config"];
    if call == "remotes" {
        return Ok(remotes(cfg));
    }
    if call == "disconnect" {
        let remote = text(ctx, "remote")?;
        engine::disconnect(remote, cfg)?;
        if let Ok(mut m) = passwords().lock() {
            m.remove(remote);
        }
        return Ok(json!({"op": "done"}));
    }
    // what a tool needs to run transfers and keep copies of remote files, without knowing how the plugin does either
    match call {
        // the shell line that runs `steps` (each a list of `xfer` arguments, the verb first) one after the other
        "xfer_line" => {
            let steps: Vec<Vec<String>> = ctx["steps"]
                .as_array()
                .map(|a| {
                    a.iter().map(|s| s.as_array().map(|x| x.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default()).collect()
                })
                .unwrap_or_default();
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            // the settings (and the passwords in them) go in the ENVIRONMENT of the job, never in the line: a line is the argument of `sh -c`,
            // which any user of the machine can read in `ps`
            let all = with_all_passwords(cfg);
            if ctx["env"].as_bool() == Some(true) {
                return Ok(json!({"op": "line", "line": xfer_line(&exe, &steps), "env": xfer_env(&all)}));
            }
            // a tool that does not say it takes the environment (an lvc from before) gets the line the way it always was, with the settings in it:
            // it keeps working until it is installed again — and the passwords are in its `ps` until then (the new one asks with `env: true`)
            let line = format!("export LVIM_FUZZY_REMOTE_CONFIG={}; {}", engine::quote(&all.to_string()), xfer_line(&exe, &steps));
            return Ok(json!({"op": "line", "line": line}));
        }
        "cache_file" => {
            let p = engine::cache_file(text(ctx, "remote")?, text(ctx, "path")?, ctx["size"].as_u64().unwrap_or(0), ctx["mtime"].as_i64().unwrap_or(0));
            return Ok(json!({"op": "path", "path": p}));
        }
        "cache_dir" => return Ok(json!({"op": "path", "path": engine::cache_dir()})),
        // what the tool needs to know of each place: its kind (the icon), and the ssh way in where it has one (a tool may run a program there)
        "places" => {
            let mut m = serde_json::Map::new();
            for r in remotes(cfg)["remotes"].as_array().into_iter().flatten() {
                let (name, engine) = (r["name"].as_str().unwrap_or(""), r["engine"].as_str().unwrap_or("rclone"));
                let site = &r["site"];
                let ssh = if engine == "sftp" && site["host"].is_string() {
                    json!({"host": site["host"], "user": site["user"], "port": site["port"], "key": site["key"]})
                } else {
                    Value::Null
                };
                m.insert(
                    name.to_string(),
                    json!({"kind": if engine == "rclone" { "cloud" } else if engine == "mount" { "mount" } else { "server" }, "ssh": ssh}),
                );
            }
            return Ok(json!({"op": "places", "places": m}));
        }
        "prune" => {
            engine::prune_cache(cfg["cache"].as_u64().unwrap_or(512));
            return Ok(json!({"op": "done"}));
        }
        _ => {}
    }
    if !["list", "stat", "mkdir", "rm", "mv", "cat", "chmod", "chown", "symlink", "users", "walk"].contains(&call) {
        return Err(format!("no such function: {call}"));
    }
    let remote = text(ctx, "remote")?;
    let path = text(ctx, "path")?;
    // a site given with the call itself (a quick connection): it is the remote's entry
    let with_site;
    let cfg = if ctx["site"].is_object() {
        let mut c = cfg.clone();
        if !c["remotes"].is_object() {
            c["remotes"] = json!({});
        }
        c["remotes"][remote] = ctx["site"].clone();
        with_site = c;
        &with_site
    } else {
        cfg
    };
    let with_pw = with_password(cfg, remote);
    let be = backend(remote, &with_pw)?;
    Ok(match call {
        "list" => {
            // the path the engine really listed (an sftp `~` is the home directory): the tool shows that one
            let (entries, canonical) = be.list_with_path(path)?;
            let mut v = json!({"op": "list", "entries": entries.iter().map(engine::Entry::json).collect::<Vec<_>>()});
            if let Some(c) = canonical.filter(|c| c != path) {
                v["path"] = json!(c);
            }
            v
        }
        "stat" => json!({"op": "stat", "entry": be.stat(path)?.map(|e| e.json())}),
        "mkdir" => {
            be.mkdir(path)?;
            json!({"op": "done"})
        }
        "rm" => {
            be.rm(path, ctx["dir"].as_bool().unwrap_or(false))?;
            json!({"op": "done"})
        }
        "mv" => {
            be.mv(path, text(ctx, "to")?)?;
            json!({"op": "done"})
        }
        "chmod" => {
            let mode = u32::from_str_radix(text(ctx, "mode")?.trim_start_matches("0o"), 8).map_err(|_| "`mode` is an octal number".to_string())?;
            be.chmod(path, mode & 0o7777)?;
            json!({"op": "done"})
        }
        "chown" => {
            be.chown(path, ctx["user"].as_str().filter(|u| !u.is_empty()), ctx["group"].as_str().filter(|g| !g.is_empty()))?;
            json!({"op": "done"})
        }
        "symlink" => {
            be.symlink(text(ctx, "target")?, path)?;
            json!({"op": "done"})
        }
        "users" => {
            let (users, groups) = be.users()?;
            json!({
                "op": "users",
                "users": users.iter().map(|u| json!({"name": u.name, "uid": u.uid, "gid": u.gid, "real": u.real})).collect::<Vec<_>>(),
                "groups": groups.iter().map(|g| json!({"name": g.name, "gid": g.gid, "members": g.members, "real": g.real})).collect::<Vec<_>>(),
            })
        }
        "walk" => {
            let limit = ctx["limit"].as_u64().unwrap_or(20_000).clamp(1, 1_000_000) as usize;
            let depth = ctx["depth"].as_u64().unwrap_or(8).clamp(1, 64) as usize;
            let v = be.walk(path, limit, depth)?;
            json!({"op": "walk", "entries": v.iter().map(|(p, d)| json!({"path": p, "dir": d})).collect::<Vec<_>>(), "truncated": v.len() >= limit})
        }
        _ => {
            let limit = ctx["limit"].as_u64().unwrap_or(1 << 20).clamp(1, 64 << 20);
            json!({"op": "cat", "text": String::from_utf8_lossy(&be.cat(path, limit)?)})
        }
    })
}

/// The remotes there are: the ones the configuration names, and the ones `rclone listremotes` gives.
fn remotes(cfg: &Value) -> Value {
    let mut v: Vec<Value> = Vec::new();
    if let Some(r) = cfg["remotes"].as_object() {
        for (name, def) in r {
            let engine = def["engine"].as_str().unwrap_or("rclone");
            let who = match (def["user"].as_str(), def["host"].as_str()) {
                (Some(u), Some(h)) => format!("{u}@{h}"),
                (None, Some(h)) => h.to_string(),
                _ => def["remote"].as_str().or(def["root"].as_str()).unwrap_or("").to_string(),
            };
            v.push(json!({"name": name, "engine": engine, "detail": who, "path": def["path"].as_str(), "site": def}));
        }
    }
    for name in rclone_remotes() {
        if !v.iter().any(|x| x["name"] == name.as_str()) {
            v.push(json!({"name": name, "engine": "rclone"}));
        }
    }
    json!({"op": "remotes", "remotes": v})
}

/// The stand-alone `xfer VERB …` (the settings as JSON in `LVIM_FUZZY_REMOTE_CONFIG`) — what a tool runs as a job of its own,
/// several in a row with `&&`:
///
/// | verb | does |
/// |---|---|
/// | `get REMOTE PATH LOCAL` / `put REMOTE PATH LOCAL` | copies a file or a tree between the remote and the local disk |
/// | `rm REMOTE PATH [dir]` | removes a file (or, with `dir`, a directory and what is in it) |
/// | `mkdir REMOTE PATH` / `touch REMOTE PATH` | makes a directory / an empty file |
/// | `mv REMOTE PATH TO` | moves or renames inside the remote |
/// | `chmod REMOTE PATH MODE` / `chown REMOTE PATH USER GROUP` / `symlink REMOTE PATH TARGET` | permissions (octal), owner and group (the remote's names; an empty one is left), a symbolic link `PATH` to `TARGET` |
///
/// Prints `{"progress":[done,total]}` lines (the transfers), then `{"ok":true}` or `{"error":"…"}`; the exit status says
/// which. Returns that status.
pub fn xfer(args: &[String]) -> i32 {
    let fail = |e: &str| {
        println!("{}", json!({"error": e}));
        1
    };
    let usage = "usage: xfer get|put REMOTE PATH LOCAL | rm REMOTE PATH [dir] | mkdir|touch REMOTE PATH | mv REMOTE PATH TO | chmod REMOTE PATH MODE | chown REMOTE PATH USER GROUP | symlink REMOTE PATH TARGET";
    let Some(verb) = args.first() else { return fail(usage) };
    let rest: Vec<&str> = args[1..].iter().map(String::as_str).collect();
    let cfg: Value = std::env::var("LVIM_FUZZY_REMOTE_CONFIG").ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(json!({}));
    let Some(&remote) = rest.first() else { return fail(usage) };
    let be = match backend(remote, &cfg) {
        Ok(b) => b,
        Err(e) => return fail(&e),
    };
    let mut last = std::time::Instant::now() - Duration::from_secs(1);
    let mut progress = |done: u64, total: u64| {
        if last.elapsed() >= Duration::from_millis(150) {
            last = std::time::Instant::now();
            println!("{}", json!({"progress": [done, total]}));
        }
    };
    let done = match (verb.as_str(), &rest[1..]) {
        ("get", [path, local]) => be.transfer(Way::Get, path, Path::new(local), &mut progress),
        ("put", [path, local]) => be.transfer(Way::Put, path, Path::new(local), &mut progress),
        ("rm", [path]) => be.rm(path, false),
        ("rm", [path, "dir"]) => be.rm(path, true),
        ("mkdir", [path]) => be.mkdir(path),
        ("touch", [path]) => be.touch(path),
        ("mv", [path, to]) => be.mv(path, to),
        ("chmod", [path, mode]) => match u32::from_str_radix(mode, 8) {
            Ok(m) => be.chmod(path, m & 0o7777),
            Err(_) => Err("the mode is an octal number".into()),
        },
        ("chown", [path, user, group]) => be.chown(path, Some(*user).filter(|u| !u.is_empty()), Some(*group).filter(|g| !g.is_empty())),
        ("symlink", [path, target]) => be.symlink(target, path),
        _ => return fail(usage),
    };
    match done {
        Ok(()) => {
            println!("{}", json!({"ok": true}));
            0
        }
        Err(e) => fail(&e),
    }
}

/// The command that runs one `xfer` verb as a job of its own: `<exe> --lvim-plugin remote xfer VERB ARGS…`, the settings
/// (`Remote::config`) in its environment. Its standard output is the progress (JSON lines, see [`xfer`]); stopping it (a
/// signal) stops the work.
pub fn xfer_command(exe: &Path, args: &[&str], config: &Value) -> std::process::Command {
    let mut c = std::process::Command::new(exe);
    c.arg("xfer").args(args).env("LVIM_FUZZY_REMOTE_CONFIG", config.to_string());
    c
}

/// A shell line that runs several `xfer` verbs in a row (`a && b && c`): each a list of arguments, the first being the verb. The tools
/// run it with `sh -c` as one job, with [`xfer_env`] in its environment (the line itself holds no settings and no passwords).
pub fn xfer_line(exe: &Path, steps: &[Vec<String>]) -> String {
    let parts: Vec<String> = steps
        .iter()
        .map(|s| {
            let args: Vec<String> = s.iter().map(|a| engine::quote(a)).collect();
            format!("{} xfer {}", engine::quote(&exe.to_string_lossy()), args.join(" "))
        })
        .collect();
    parts.join(" && ")
}

/// The environment the `xfer_line` job runs with: the settings, as the `xfer` verbs read them.
pub fn xfer_env(config: &Value) -> Value {
    json!({ "LVIM_FUZZY_REMOTE_CONFIG": config.to_string() })
}

/// The engines that need no definition, each with the program it runs, if any (for `--list`: is it installed?).
pub const BUILTIN_ENGINES: [(&str, Option<&str>); 4] = [("rclone", Some("rclone")), ("sftp", None), ("ftp", None), ("mount", None)];

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> lvim_fuzzy_plugin::testutil::TempDir {
        lvim_fuzzy_plugin::testutil::TempDir::new("lvim-fuzzy-plugin-remote", name)
    }

    fn call(c: &str, remote: &str, path: &str, cfg: Value, extra: Value) -> Result<Value, String> {
        let mut ctx = json!({"call": c, "remote": remote, "path": path, "config": cfg});
        if let Value::Object(m) = extra {
            for (k, v) in m {
                ctx[k] = v;
            }
        }
        answer(&ctx)
    }

    /// A remote served by the `mount` engine on a plain directory (what a mounted sshfs looks like to the plugin).
    fn mounted(root: &Path) -> Value {
        json!({"remotes": {"m": {"engine": "mount", "root": root}}})
    }

    #[test]
    fn the_time_of_an_lsjson_entry() {
        assert_eq!(engine::parse_time("1970-01-01T00:00:00Z"), 0);
        assert_eq!(engine::parse_time("2026-11-22T10:00:00Z"), 1_795_341_600);
        assert_eq!(engine::parse_time("2026-11-22T12:00:00.123456789+02:00"), 1_795_341_600);
        assert_eq!(engine::parse_time("2026-11-22T05:00:00-05:00"), 1_795_341_600);
        assert_eq!(engine::parse_time("nonsense"), 0);
    }

    #[test]
    fn a_mounted_remote_lists_makes_moves_and_removes() {
        let d = tmp("mount");
        std::fs::write(d.join("a.txt"), "hello").unwrap();
        let cfg = mounted(&d);
        let v = call("list", "m", "/", cfg.clone(), json!({})).unwrap();
        assert_eq!(v["entries"][0]["name"], "a.txt");
        assert_eq!(v["entries"][0]["size"], 5);
        assert_eq!(v["entries"][0]["dir"], false);
        assert!(v["entries"][0]["mode"].is_number());
        call("mkdir", "m", "/sub/deep", cfg.clone(), json!({})).unwrap();
        assert!(d.join("sub/deep").is_dir());
        call("mv", "m", "/a.txt", cfg.clone(), json!({"to": "/sub/b.txt"})).unwrap();
        assert!(d.join("sub/b.txt").exists() && !d.join("a.txt").exists());
        let st = call("stat", "m", "/sub/b.txt", cfg.clone(), json!({})).unwrap();
        assert_eq!(st["entry"]["name"], "b.txt");
        assert!(call("stat", "m", "/nope", cfg.clone(), json!({})).unwrap()["entry"].is_null());
        let c = call("cat", "m", "/sub/b.txt", cfg.clone(), json!({"limit": 3})).unwrap();
        assert_eq!(c["text"], "hel");
        call("rm", "m", "/sub", cfg, json!({"dir": true})).unwrap();
        assert!(!d.join("sub").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_engine_of_your_own_is_commands() {
        let d = tmp("command");
        let cfg = json!({
            "remotes": {"box": {"engine": "mine"}},
            "engines": {"mine": {
                "kind": "command",
                "list": "printf '%s' '[{\"Name\":\"x.txt\",\"Size\":3,\"IsDir\":false,\"ModTime\":\"2026-11-22T10:00:00Z\"},{\"Name\":\"d\",\"IsDir\":true,\"Size\":-1}]'",
                "mkdir": format!("mkdir -p {}/{{path}}", d.display()),
            }}
        });
        let v = call("list", "box", "/", cfg.clone(), json!({})).unwrap();
        assert_eq!(v["entries"][0]["name"], "x.txt");
        assert_eq!(v["entries"][0]["mtime"], 1_795_341_600);
        assert_eq!(v["entries"][1]["dir"], true);
        assert_eq!(v["entries"][1]["size"], 0);
        // a command it does not have is said as that
        let e = call("rm", "box", "/x", cfg, json!({})).unwrap_err();
        assert!(e.contains("no `rm` command"), "{e}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn unknown_engines_calls_and_remotes_are_errors_with_the_reason() {
        let e = call("list", "r", "/", json!({"remotes": {"r": {"engine": "ghost"}}}), json!({})).unwrap_err();
        assert!(e.contains("engine \"ghost\""), "{e}");
        let e = call("list", "r", "/", json!({"remotes": {"r": {"engine": "mount", "root": "/nonexistent/dir"}}}), json!({})).unwrap_err();
        assert!(e.contains("not a directory"), "{e}");
        assert!(answer(&json!({"call": "other"})).is_err());
        assert!(answer(&json!({"call": "list", "path": "/"})).is_err());
    }

    #[test]
    fn an_error_is_the_reason_not_the_log() {
        let e = engine::backend("nosuch-remote", &json!({})).ok().map(|b| b.list("/")).unwrap_or(Err("no rclone".into()));
        let e = e.unwrap_err();
        assert!(!e.contains("NOTICE") && !e.contains("2026"), "{e}");
    }

    #[test]
    fn remotes_come_from_the_configuration() {
        let v = answer(&json!({"call": "remotes", "config": {"remotes": {"work": {"engine": "mount"}}}})).unwrap();
        assert!(v["remotes"].as_array().unwrap().iter().any(|r| r["name"] == "work" && r["engine"] == "mount"));
    }

    #[test]
    fn a_transfer_copies_a_tree_both_ways_with_progress() {
        let d = tmp("xfer");
        let (remote, local) = (d.join("remote"), d.join("local"));
        std::fs::create_dir_all(remote.join("t/u")).unwrap();
        std::fs::write(remote.join("t/a"), vec![1u8; 3000]).unwrap();
        std::fs::write(remote.join("t/u/b"), "b").unwrap();
        let be = backend("m", &mounted(&remote)).unwrap();
        let mut seen = 0;
        be.transfer(Way::Get, "/t", &local.join("t"), &mut |done, total| {
            seen = done;
            assert_eq!(total, 3001);
        })
        .unwrap();
        assert_eq!(seen, 3001);
        assert_eq!(std::fs::read(local.join("t/u/b")).unwrap(), b"b");
        be.transfer(Way::Put, "/up", &local.join("t"), &mut |_, _| {}).unwrap();
        assert!(remote.join("up/a").exists() && remote.join("up/u/b").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn permissions_owner_links_users_and_walk_on_a_mounted_remote() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let d = tmp("caps");
        std::fs::create_dir_all(d.join("etc")).unwrap();
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        std::fs::write(d.join("a/f.txt"), "x").unwrap();
        std::fs::write(d.join("a/b/g.txt"), "y").unwrap();
        // the remote machine's own users and groups (the mount's /etc), the current ids among them
        let (uid, gid) = (std::fs::metadata(&d).unwrap().uid(), std::fs::metadata(&d).unwrap().gid());
        std::fs::write(d.join("etc/passwd"), format!("root:x:0:0:r:/root:/bin/sh\nme:x:{uid}:{gid}:m:/home/me:/bin/zsh\ndaemon:x:2:2::/:/usr/sbin/nologin\n"))
            .unwrap();
        std::fs::write(d.join("etc/group"), format!("root:x:0:\nstaff:x:{gid}:me,other\nsys:x:3:\n")).unwrap();
        let cfg = mounted(&d);
        let u = call("users", "m", "/", cfg.clone(), json!({})).unwrap();
        let names: Vec<&str> = u["users"].as_array().unwrap().iter().filter(|x| x["real"] == true).map(|x| x["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"root") || uid != 0, "{names:?}");
        assert!(u["users"].as_array().unwrap().iter().any(|x| x["name"] == "me" && x["real"] == true));
        assert!(u["users"].as_array().unwrap().iter().any(|x| x["name"] == "daemon" && x["real"] == false));
        let staff = u["groups"].as_array().unwrap().iter().find(|g| g["name"] == "staff").unwrap();
        assert_eq!(staff["members"], json!(["me", "other"]));
        call("chmod", "m", "/a/f.txt", cfg.clone(), json!({"mode": "640"})).unwrap();
        assert_eq!(std::fs::metadata(d.join("a/f.txt")).unwrap().permissions().mode() & 0o7777, 0o640);
        assert!(call("chmod", "m", "/a/f.txt", cfg.clone(), json!({"mode": "9z"})).is_err());
        // an owner by the REMOTE's names (the ids of the current user: allowed without root)
        call("chown", "m", "/a/f.txt", cfg.clone(), json!({"user": "me", "group": "staff"})).unwrap();
        let e = call("chown", "m", "/a/f.txt", cfg.clone(), json!({"user": "ghost"})).unwrap_err();
        assert!(e.contains("no user `ghost` on the remote"), "{e}");
        call("symlink", "m", "/a/ln", cfg.clone(), json!({"target": "f.txt"})).unwrap();
        assert_eq!(std::fs::read_link(d.join("a/ln")).unwrap().to_str(), Some("f.txt"));
        let w = call("walk", "m", "/a", cfg.clone(), json!({})).unwrap();
        let paths: Vec<&str> = w["entries"].as_array().unwrap().iter().map(|e| e["path"].as_str().unwrap()).collect();
        assert!(paths.contains(&"f.txt") && paths.contains(&"b") && paths.contains(&"b/g.txt"), "{paths:?}");
        let w = call("walk", "m", "/a", cfg.clone(), json!({"limit": 2})).unwrap();
        assert_eq!((w["entries"].as_array().unwrap().len(), w["truncated"].as_bool()), (2, Some(true)));
        let w = call("walk", "m", "/a", cfg, json!({"depth": 1})).unwrap();
        assert!(!w["entries"].as_array().unwrap().iter().any(|e| e["path"] == "b/g.txt"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_site_given_with_the_call_is_the_remote_and_the_cache_names_are_stable() {
        let d = tmp("site");
        std::fs::write(d.join("z.txt"), "z").unwrap();
        let v = call("list", "quick", "/", json!({}), json!({"site": {"engine": "mount", "root": d.to_path_buf()}})).unwrap();
        assert_eq!(v["entries"][0]["name"], "z.txt");
        let a = engine::cache_file("w", "/srv/a b.txt", 5, 7);
        assert_eq!(a, engine::cache_file("w", "/srv/a b.txt", 5, 7));
        assert_ne!(a, engine::cache_file("w", "/srv/a b.txt", 6, 7));
        assert_eq!(a.file_name().unwrap(), "a b.txt");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn disconnecting_a_remote_that_is_not_connected_is_fine_and_a_root_mounted_before_is_left_alone() {
        let d = tmp("disc");
        let cfg = mounted(&d);
        assert_eq!(answer(&json!({"call": "disconnect", "remote": "m", "config": cfg})).unwrap()["op"], "done");
        assert!(d.is_dir());
        // an sftp remote with nothing open: nothing to close
        assert_eq!(answer(&json!({"call": "disconnect", "remote": "s", "config": {"remotes": {"s": {"engine": "sftp", "host": "h"}}}})).unwrap()["op"], "done");
        assert!(answer(&json!({"call": "disconnect", "config": {}})).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_mount_made_in_the_form_gets_its_command() {
        let c = |v: Value| engine::mount_command(&v);
        assert_eq!(
            c(json!({"via": "sshfs", "host": "work", "user": "me", "port": 2222, "key": "~/.ssh/id_a", "folder": "/srv"})).as_deref(),
            Some("sshfs me@work:/srv {mnt} -o reconnect,ServerAliveInterval=15,port=2222,IdentityFile=~/.ssh/id_a")
        );
        assert_eq!(c(json!({"via": "sshfs", "host": "work"})).as_deref(), Some("sshfs work: {mnt} -o reconnect,ServerAliveInterval=15"));
        assert_eq!(c(json!({"via": "rclone", "remote": "gdrive:", "folder": "docs"})).as_deref(), Some("rclone mount --daemon 'gdrive:docs' {mnt}"));
        // no host / no remote / your own command: nothing is made
        assert!(c(json!({"via": "sshfs"})).is_none() && c(json!({"via": "rclone"})).is_none() && c(json!({"mount": "x"})).is_none());
    }

    #[test]
    fn the_verbs_of_xfer_and_the_line_that_chains_them() {
        let d = tmp("verbs");
        let cfg = mounted(&d);
        let be = backend("m", &cfg).unwrap();
        be.touch("/e.txt").unwrap();
        be.symlink("e.txt", "/lnk").unwrap();
        assert_eq!(std::fs::read_link(d.join("lnk")).unwrap().to_str(), Some("e.txt"));
        assert_eq!(std::fs::read(d.join("e.txt")).unwrap(), b"");
        let line =
            xfer_line(Path::new("/bin/lvim it"), &[vec!["mkdir".into(), "m".into(), "/a b".into()], vec!["rm".into(), "m".into(), "/x".into(), "dir".into()]]);
        // an old caller (no `env: true`) gets the settings in the line, as before; the new one does not
        let old = answer(&json!({"call": "xfer_line", "steps": [["mkdir", "m", "/a"]], "config": cfg.clone()})).unwrap();
        assert!(old["line"].as_str().unwrap().starts_with("export LVIM_FUZZY_REMOTE_CONFIG='"), "{old}");
        assert!(old.get("env").is_none());
        let new = answer(&json!({"call": "xfer_line", "steps": [["mkdir", "m", "/a"]], "config": cfg.clone(), "env": true})).unwrap();
        assert!(!new["line"].as_str().unwrap().contains("LVIM_FUZZY_REMOTE_CONFIG"));
        assert!(new["env"]["LVIM_FUZZY_REMOTE_CONFIG"].is_string());
        // the settings are in the environment, never in the line (which `ps` shows)
        assert!(!line.contains("LVIM_FUZZY_REMOTE_CONFIG"), "{line}");
        assert_eq!(xfer_env(&cfg)["LVIM_FUZZY_REMOTE_CONFIG"], cfg.to_string());
        assert!(line.contains("'/bin/lvim it' xfer 'mkdir' 'm' '/a b' && '/bin/lvim it'"), "{line}");
        // a verb with the wrong arguments is a usage error, not a panic
        assert_eq!(xfer(&["rm".into()]), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn rclone_serves_a_directory_when_it_is_installed() {
        if !lvim_fuzzy_plugin::have("rclone") {
            return;
        }
        let d = tmp("rclone");
        std::fs::write(d.join("f.txt"), "12345").unwrap();
        std::fs::create_dir_all(d.join("sub")).unwrap();
        // the on-the-fly `:local:` backend: no configuration needed
        let cfg = json!({});
        let root = d.display().to_string();
        let v = call("list", ":local", &root, cfg.clone(), json!({})).unwrap();
        let names: Vec<&str> = v["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"f.txt") && names.contains(&"sub"), "{names:?}");
        let f = v["entries"].as_array().unwrap().iter().find(|e| e["name"] == "f.txt").unwrap();
        assert_eq!(f["size"], 5);
        assert!(f["mtime"].as_i64().unwrap() > 1_700_000_000);
        let p = |n: &str| format!("{root}/{n}");
        call("mkdir", ":local", &p("made/deep"), cfg.clone(), json!({})).unwrap();
        call("mv", ":local", &p("f.txt"), cfg.clone(), json!({"to": p("made/g.txt")})).unwrap();
        assert!(d.join("made/g.txt").exists());
        assert_eq!(call("cat", ":local", &p("made/g.txt"), cfg.clone(), json!({"limit": 2})).unwrap()["text"], "12");
        assert!(call("stat", ":local", &p("nope"), cfg.clone(), json!({})).unwrap()["entry"].is_null());
        assert_eq!(call("stat", ":local", &p("made"), cfg.clone(), json!({})).unwrap()["entry"]["dir"], true);
        // a transfer, with the progress
        let be = backend(":local", &cfg).unwrap();
        let dst = d.join("copy.txt");
        be.transfer(Way::Get, &p("made/g.txt"), &dst, &mut |_, _| {}).unwrap();
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "12345");
        call("rm", ":local", &p("made"), cfg, json!({"dir": true})).unwrap();
        assert!(!d.join("made").exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}
