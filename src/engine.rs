//! The engines: how the files of ONE remote are listed, made, removed, moved and transferred. A remote is a name; the
//! configuration (`[config.remotes.<name>] engine = …`) says which engine serves it, `rclone` when it says nothing.
//!
//! - `rclone`: the program of that name (`lsjson`, `copyto`, `moveto`, `deletefile`, `purge`, `mkdir`, `cat`); its
//!   remotes are the ones `rclone listremotes` gives, and `rclone config` is where they are made.
//! - `sftp`: SFTP over SSH with libssh2 (an ssh-agent or a key, `~/.ssh/config` understood); `ftp`: plain FTP.
//! - `mount`: a directory the remote is mounted on (`sshfs`, `rclone mount`, `gio mount`, … — a `mount` command in
//!   the configuration, or a `root` that is mounted already); the files are then ordinary files.
//! - any other name: an engine of your own, `[config.engines.<name>] kind = "command"` with the commands to run.

use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

/// One entry of a remote directory.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub name: String,
    pub dir: bool,
    pub size: u64,
    /// Seconds since the epoch.
    pub mtime: i64,
    /// Unix permissions, when the engine knows them (a cloud has none).
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    /// Where a symbolic link points.
    pub link: Option<String>,
}

impl Entry {
    pub fn json(&self) -> Value {
        let mut v = json!({"name": self.name, "dir": self.dir, "size": self.size, "mtime": self.mtime});
        for (k, x) in [("mode", self.mode), ("uid", self.uid), ("gid", self.gid)] {
            if let Some(x) = x {
                v[k] = json!(x);
            }
        }
        if let Some(l) = &self.link {
            v["link"] = json!(l);
        }
        v
    }
}

/// A user of the remote machine (a line of its `/etc/passwd`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct User {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    /// A person (uid 0 or 1000–59999, with a shell that logs in), not a service account.
    pub real: bool,
}

/// A group of the remote machine (a line of its `/etc/group`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub name: String,
    pub gid: u32,
    pub members: Vec<String>,
    /// root, or gid 1000–59999.
    pub real: bool,
}

pub fn parse_passwd(text: &str) -> Vec<User> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            let (uid, gid) = (f.get(2)?.parse::<u32>().ok()?, f.get(3)?.parse::<u32>().ok()?);
            let shell = f.get(6).copied().unwrap_or("");
            let login = !(shell.ends_with("nologin") || shell.ends_with("false") || shell.is_empty());
            Some(User { name: f.first()?.to_string(), uid, gid, real: (uid == 0 || (1000..60000).contains(&uid)) && login })
        })
        .collect()
}

pub fn parse_group(text: &str) -> Vec<Group> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            let gid = f.get(2)?.parse::<u32>().ok()?;
            Some(Group {
                name: f.first()?.to_string(),
                gid,
                members: f.get(3).unwrap_or(&"").split(',').filter(|m| !m.is_empty()).map(str::to_string).collect(),
                real: gid == 0 || (1000..60000).contains(&gid),
            })
        })
        .collect()
}

/// Where a downloaded copy of a remote file lives (the same for the same remote, path, size and time): a preview, an
/// edit, an archive being entered. `<cache>/files/<key>/<name>`.
pub fn cache_file(remote: &str, path: &str, size: u64, mtime: i64) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (remote, path, size, mtime).hash(&mut h);
    let name = path.trim_end_matches('/').rsplit('/').next().filter(|n| !n.is_empty()).unwrap_or("file");
    cache_dir().join("files").join(format!("{:016x}", h.finish())).join(name)
}

/// Keep the downloaded copies under `limit_mb` megabytes: the least recently used directories go first.
pub fn prune_cache(limit_mb: u64) {
    let root = cache_dir().join("files");
    let Ok(rd) = std::fs::read_dir(&root) else { return };
    let mut dirs: Vec<(std::time::SystemTime, u64, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            m.is_dir().then(|| (m.modified().unwrap_or(std::time::UNIX_EPOCH), tree_size(&e.path()), e.path()))
        })
        .collect();
    let mut total: u64 = dirs.iter().map(|d| d.1).sum();
    dirs.sort();
    for (_, size, p) in dirs {
        if total <= limit_mb << 20 {
            break;
        }
        if p.starts_with(&root) && std::fs::remove_dir_all(&p).is_ok() {
            total -= size;
        }
    }
}

/// The engine that serves a remote, with what it needs.
pub enum Backend {
    Rclone {
        remote: String,
    },
    /// SFTP over SSH (libssh2): the remote's name and its entry of the configuration.
    Sftp {
        name: String,
        def: Value,
    },
    /// plain FTP
    Ftp {
        name: String,
        def: Value,
    },
    Mount {
        root: PathBuf,
    },
    Command {
        remote: String,
        spec: Value,
    },
}

/// Which way a transfer goes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Way {
    /// remote → local
    Get,
    /// local → remote
    Put,
}

/// Where the plugin keeps what it downloads and mounts: `$XDG_CACHE_HOME/lvim-fuzzy-remote`.
pub fn cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache"))
        .join("lvim-fuzzy-remote")
}

pub use lvim_fuzzy_plugin::types::quote;

/// A template with `{name}` replaced by the quoted value of each variable.
pub fn expand(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = template.to_string();
    for (k, v) in vars {
        out = out.replace(&format!("{{{k}}}"), &quote(v));
    }
    out
}

/// The reason in a program's error output: rclone's last `CRITICAL:` / `ERROR :` line without its date and level, else the
/// last line.
fn reason(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.contains(" NOTICE: ")).collect();
    let tagged = lines.iter().rev().find_map(|l| l.find("CRITICAL: ").map(|i| &l[i + 10..]).or_else(|| l.find("ERROR : ").map(|i| &l[i + 8..])));
    tagged.or(lines.last().copied()).unwrap_or("").to_string()
}

/// Run a command line in a shell; its standard output, or the text of its error.
fn sh(line: &str) -> Result<Vec<u8>, String> {
    let o = Command::new("sh").arg("-c").arg(line).stdin(Stdio::null()).output().map_err(|e| format!("{line}: {e}"))?;
    if o.status.success() {
        Ok(o.stdout)
    } else {
        let err = reason(&o.stderr);
        Err(if err.is_empty() { format!("`{}` failed ({})", line.split_whitespace().next().unwrap_or(line), o.status) } else { err })
    }
}

/// `2026-11-22T10:00:00.123456789+02:00` as seconds since the epoch (0 when it does not read).
pub fn parse_time(s: &str) -> i64 {
    let b = s.as_bytes();
    let num = |a: usize, n: usize| -> Option<i64> { s.get(a..a + n)?.parse().ok() };
    let (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(se)) = (num(0, 4), num(5, 2), num(8, 2), num(11, 2), num(14, 2), num(17, 2)) else {
        return 0;
    };
    // days since 1970-01-01 of a civil date (Howard Hinnant's algorithm)
    let (y2, m2) = if mo <= 2 { (y - 1, mo + 9) } else { (y, mo - 3) };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * m2 + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let mut t = days * 86_400 + h * 3600 + mi * 60 + se;
    // the zone: Z, or +HH:MM / -HH:MM after the (optional) fraction
    let mut i = 19;
    if b.get(i) == Some(&b'.') {
        i += 1;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    if let (Some(sign), Some(zh), Some(zm)) = (b.get(i), num(i + 1, 2), num(i + 4, 2))
        && (*sign == b'+' || *sign == b'-')
    {
        let off = zh * 3600 + zm * 60;
        t -= if *sign == b'+' { off } else { -off };
    }
    t
}

/// The entries of an `lsjson` document (`rclone lsjson`, or a command printing the same).
pub fn lsjson_entries(text: &str) -> Result<Vec<Entry>, String> {
    let v: Value = serde_json::from_str(text.trim()).map_err(|e| format!("not an lsjson list: {e}"))?;
    let arr = v.as_array().ok_or("not an lsjson list")?;
    Ok(arr.iter().filter_map(lsjson_entry).collect())
}

fn lsjson_entry(v: &Value) -> Option<Entry> {
    let name = v.get("Name").and_then(Value::as_str).or_else(|| v.get("Path").and_then(Value::as_str))?;
    let dir = v.get("IsDir").and_then(Value::as_bool).unwrap_or(false);
    Some(Entry {
        name: name.to_string(),
        dir,
        size: v.get("Size").and_then(Value::as_i64).filter(|s| *s >= 0).unwrap_or(0) as u64,
        mtime: v.get("ModTime").and_then(Value::as_str).map(parse_time).unwrap_or(0),
        mode: None,
        uid: None,
        gid: None,
        link: None,
    })
}

/// The engine of `remote`, as the configuration says (`rclone` when it says nothing).
pub fn backend(remote: &str, cfg: &Value) -> Result<Backend, String> {
    let r = &cfg["remotes"][remote];
    let engine = r["engine"].as_str().unwrap_or("rclone");
    match engine {
        "rclone" => {
            if !lvim_fuzzy_plugin::have("rclone") {
                return Err(format!("`rclone` is not installed (remote `{remote}`: engine rclone)"));
            }
            // a site may name the rclone remote (or a connection string like `:sftp,host=h:`) that is not its own name
            Ok(Backend::Rclone { remote: r["remote"].as_str().filter(|x| !x.is_empty()).unwrap_or(remote).trim_end_matches(':').to_string() })
        }
        "sftp" => Ok(Backend::Sftp { name: remote.to_string(), def: r.clone() }),
        "ftp" => Ok(Backend::Ftp { name: remote.to_string(), def: r.clone() }),
        "mount" => {
            let root = r["root"].as_str().map(PathBuf::from).unwrap_or_else(|| cache_dir().join("mnt").join(remote.replace('/', "_")));
            if let Some(cmd) = r["mount"].as_str().filter(|c| !c.is_empty()).map(str::to_string).or_else(|| mount_command(r)) {
                ensure_mounted(&root, &cmd)?;
            } else if !root.is_dir() {
                return Err(format!("remote `{remote}`: `root` {} is not a directory (and there is no `mount` command)", root.display()));
            }
            Ok(Backend::Mount { root })
        }
        name => match cfg["engines"][name].as_object() {
            Some(e) if e.get("kind").and_then(Value::as_str).unwrap_or("command") == "command" => {
                Ok(Backend::Command { remote: remote.to_string(), spec: cfg["engines"][name].clone() })
            }
            Some(e) => Err(format!("engines.{name}: kind `{}` — only \"command\" can be defined", e.get("kind").and_then(Value::as_str).unwrap_or(""))),
            None => Err(format!("remote `{remote}`: engine \"{name}\" is neither built in (rclone, mount) nor defined in [engines.{name}]")),
        },
    }
}

/// The command that mounts a remote made in the tools' form (`via`): `sshfs` for an SSH server, `rclone` for an rclone remote.
/// A site that has its own `mount` command (or no `via`) gets none made here. `{mnt}` is where it is mounted.
pub fn mount_command(def: &Value) -> Option<String> {
    let q = |s: &str| quote(s);
    let text = |k: &str| def[k].as_str().filter(|v| !v.is_empty());
    match text("via")? {
        "sshfs" => {
            let host = text("host")?;
            let who = match text("user") {
                Some(u) => format!("{u}@{host}"),
                None => host.to_string(),
            };
            let mut opts = "reconnect,ServerAliveInterval=15".to_string();
            if let Some(p) = def["port"].as_u64() {
                opts += &format!(",port={p}");
            }
            if let Some(k) = text("key") {
                opts += &format!(",IdentityFile={k}");
            }
            Some(format!("sshfs {}:{} {{mnt}} -o {}", q(&who).trim_matches('\''), text("folder").unwrap_or(""), opts))
        }
        "rclone" => {
            let remote = text("remote")?.trim_end_matches(':');
            Some(format!("rclone mount --daemon {} {{mnt}}", q(&format!("{remote}:{}", text("folder").unwrap_or("")))))
        }
        _ => None,
    }
}

/// Disconnect `remote`: the cached connection of an sftp / ftp remote is closed, a mount the plugin made is unmounted. Nothing is
/// done to a remote that is not connected.
pub fn disconnect(remote: &str, cfg: &Value) -> Result<(), String> {
    let r = &cfg["remotes"][remote];
    match r["engine"].as_str().unwrap_or("rclone") {
        "sftp" => crate::sftp::forget(remote),
        "ftp" => crate::ftp::forget(remote),
        "mount" => {
            // only a mount made here (by a `mount` command or `via`) is unmounted: a `root` that was mounted before is left alone
            if r["mount"].as_str().filter(|c| !c.is_empty()).is_some() || mount_command(r).is_some() {
                let root = r["root"].as_str().map(PathBuf::from).unwrap_or_else(|| cache_dir().join("mnt").join(remote.replace('/', "_")));
                if is_mounted(&root) {
                    let m = root.to_string_lossy().into_owned();
                    sh(&format!("fusermount3 -u {q} 2>/dev/null || fusermount -u {q} 2>/dev/null || umount {q}", q = quote(&m))).map(|_| ())?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn is_mounted(dir: &Path) -> bool {
    let want = dir.to_string_lossy();
    std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default().lines().any(|l| l.split(' ').nth(4) == Some(want.as_ref()))
}

fn ensure_mounted(root: &Path, cmd: &str) -> Result<(), String> {
    if is_mounted(root) {
        return Ok(());
    }
    std::fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
    sh(&expand(cmd, &[("mnt", &root.to_string_lossy())])).map(|_| ())
}

/// Entries of a local directory (the `mount` engine).
fn local_list(dir: &Path) -> Result<Vec<Entry>, String> {
    let rd = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(rd.flatten().filter_map(|e| local_entry(&e.path())).collect())
}

fn local_entry(path: &Path) -> Option<Entry> {
    use std::os::unix::fs::MetadataExt;
    let md = std::fs::symlink_metadata(path).ok()?;
    let link = std::fs::read_link(path).ok().map(|t| t.to_string_lossy().into_owned());
    // a link to a directory is shown as a directory
    let dir = md.is_dir() || (md.file_type().is_symlink() && path.is_dir());
    Some(Entry {
        name: path.file_name()?.to_string_lossy().into_owned(),
        dir,
        size: md.len(),
        mtime: md.mtime(),
        mode: Some(md.mode() & 0o7777),
        uid: Some(md.uid()),
        gid: Some(md.gid()),
        link,
    })
}

fn rel(path: &str) -> &str {
    path.trim_start_matches('/')
}

impl Backend {
    fn target(remote: &str, path: &str) -> String {
        format!("{remote}:{path}")
    }

    fn cmd<'a>(spec: &'a Value, key: &str, remote: &str) -> Result<&'a str, String> {
        spec[key].as_str().filter(|c| !c.is_empty()).ok_or_else(|| format!("remote `{remote}`: this engine has no `{key}` command"))
    }

    pub fn list(&self, path: &str) -> Result<Vec<Entry>, String> {
        match self {
            Backend::Rclone { remote } => lsjson_entries(&String::from_utf8_lossy(&run("rclone", &["lsjson", &Self::target(remote, path)])?)),
            Backend::Sftp { name, def } => crate::sftp::list(name, def, path).map(|(v, _)| v),
            Backend::Ftp { name, def } => crate::ftp::list(name, def, path),
            Backend::Mount { root } => local_list(&root.join(rel(path))),
            Backend::Command { remote, spec } => {
                let line = expand(Self::cmd(spec, "list", remote)?, &[("remote", remote), ("path", path)]);
                lsjson_entries(&String::from_utf8_lossy(&sh(&line)?))
            }
        }
    }

    /// [`Backend::list`], and the canonical path of the directory when the engine knows one (`~` is the home on sftp).
    pub fn list_with_path(&self, path: &str) -> Result<(Vec<Entry>, Option<String>), String> {
        match self {
            Backend::Sftp { name, def } => crate::sftp::list(name, def, path).map(|(v, p)| (v, Some(p))),
            _ => self.list(path).map(|v| (v, None)),
        }
    }

    /// One entry (None: it is not there).
    pub fn stat(&self, path: &str) -> Result<Option<Entry>, String> {
        match self {
            Backend::Rclone { remote } => {
                let o = Command::new("rclone")
                    .args(["lsjson", "--stat", &Self::target(remote, path)])
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|e| format!("rclone: {e}"))?;
                match o.status.code() {
                    Some(0) => Ok(serde_json::from_slice::<Value>(&o.stdout).ok().as_ref().and_then(lsjson_entry)),
                    // 3: directory not found, 4: file not found
                    Some(3) | Some(4) => Ok(None),
                    _ => Err(reason(&o.stderr)),
                }
            }
            Backend::Sftp { name, def } => crate::sftp::stat(name, def, path),
            Backend::Ftp { name, def } => crate::ftp::stat(name, def, path),
            Backend::Mount { root } => Ok(local_entry(&root.join(rel(path)))),
            Backend::Command { remote, spec } => match spec["stat"].as_str().filter(|c| !c.is_empty()) {
                Some(c) => {
                    let out = sh(&expand(c, &[("remote", remote), ("path", path)]))?;
                    let text = String::from_utf8_lossy(&out);
                    if text.trim().is_empty() {
                        return Ok(None);
                    }
                    Ok(serde_json::from_str::<Value>(text.trim()).ok().as_ref().and_then(lsjson_entry))
                }
                // no `stat`: look in the parent's listing
                None => {
                    let (parent, name) = match path.trim_end_matches('/').rsplit_once('/') {
                        Some((p, n)) => (if p.is_empty() { "/" } else { p }, n),
                        None => ("", path),
                    };
                    Ok(self.list(parent)?.into_iter().find(|e| e.name == name))
                }
            },
        }
    }

    pub fn mkdir(&self, path: &str) -> Result<(), String> {
        match self {
            Backend::Rclone { remote } => run("rclone", &["mkdir", &Self::target(remote, path)]).map(|_| ()),
            Backend::Sftp { name, def } => crate::sftp::mkdir(name, def, path),
            Backend::Ftp { name, def } => crate::ftp::mkdir(name, def, path),
            Backend::Mount { root } => std::fs::create_dir_all(root.join(rel(path))).map_err(|e| e.to_string()),
            Backend::Command { remote, spec } => sh(&expand(Self::cmd(spec, "mkdir", remote)?, &[("remote", remote), ("path", path)])).map(|_| ()),
        }
    }

    /// Remove a file or a whole directory.
    pub fn rm(&self, path: &str, dir: bool) -> Result<(), String> {
        match self {
            Backend::Rclone { remote } => run("rclone", &[if dir { "purge" } else { "deletefile" }, &Self::target(remote, path)]).map(|_| ()),
            Backend::Sftp { name, def } => crate::sftp::rm(name, def, path, dir),
            Backend::Ftp { name, def } => crate::ftp::rm(name, def, path, dir),
            Backend::Mount { root } => {
                let p = root.join(rel(path));
                if dir { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) }.map_err(|e| e.to_string())
            }
            Backend::Command { remote, spec } => {
                sh(&expand(Self::cmd(spec, "rm", remote)?, &[("remote", remote), ("path", path), ("dir", if dir { "1" } else { "" })])).map(|_| ())
            }
        }
    }

    pub fn mv(&self, from: &str, to: &str) -> Result<(), String> {
        match self {
            Backend::Rclone { remote } => run("rclone", &["moveto", &Self::target(remote, from), &Self::target(remote, to)]).map(|_| ()),
            Backend::Sftp { name, def } => crate::sftp::mv(name, def, from, to),
            Backend::Ftp { name, def } => crate::ftp::mv(name, def, from, to),
            Backend::Mount { root } => std::fs::rename(root.join(rel(from)), root.join(rel(to))).map_err(|e| e.to_string()),
            Backend::Command { remote, spec } => sh(&expand(Self::cmd(spec, "mv", remote)?, &[("remote", remote), ("path", from), ("to", to)])).map(|_| ()),
        }
    }

    /// Make an empty file (the one a transfer of an empty local file would make).
    pub fn touch(&self, path: &str) -> Result<(), String> {
        let tmp = cache_dir().join(format!("empty-{}", std::process::id()));
        std::fs::create_dir_all(cache_dir()).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, b"").map_err(|e| e.to_string())?;
        let r = self.transfer(Way::Put, path, &tmp, &mut |_, _| {});
        let _ = std::fs::remove_file(&tmp);
        r
    }

    /// Set the permissions of a file or a directory (an octal mode).
    pub fn chmod(&self, path: &str, mode: u32) -> Result<(), String> {
        match self {
            Backend::Sftp { name, def } => crate::sftp::chmod(name, def, path, mode),
            Backend::Ftp { name, def } => crate::ftp::chmod(name, def, path, mode),
            Backend::Mount { root } => {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(root.join(rel(path)), std::fs::Permissions::from_mode(mode)).map_err(|e| e.to_string())
            }
            Backend::Command { remote, spec } => {
                sh(&expand(Self::cmd(spec, "chmod", remote)?, &[("remote", remote), ("path", path), ("mode", &format!("{mode:o}"))])).map(|_| ())
            }
            Backend::Rclone { remote } => Err(format!("remote `{remote}`: rclone cannot set permissions — use the `sftp` engine for it")),
        }
    }

    /// Set the owner and / or the group (names of the REMOTE machine, found in its `/etc/passwd` and `/etc/group`).
    pub fn chown(&self, path: &str, user: Option<&str>, group: Option<&str>) -> Result<(), String> {
        let ids = |be: &Backend| -> Result<(Option<u32>, Option<u32>), String> {
            let (users, groups) = be.users()?;
            let u = match user {
                Some(n) => {
                    Some(users.iter().find(|x| x.name == n).map(|x| x.uid).or_else(|| n.parse().ok()).ok_or_else(|| format!("no user `{n}` on the remote"))?)
                }
                None => None,
            };
            let g = match group {
                Some(n) => {
                    Some(groups.iter().find(|x| x.name == n).map(|x| x.gid).or_else(|| n.parse().ok()).ok_or_else(|| format!("no group `{n}` on the remote"))?)
                }
                None => None,
            };
            Ok((u, g))
        };
        match self {
            Backend::Sftp { name, def } => {
                let (u, g) = ids(self)?;
                crate::sftp::chown(name, def, path, u, g)
            }
            Backend::Mount { root } => {
                let (u, g) = ids(self)?;
                let c = std::ffi::CString::new(root.join(rel(path)).to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
                // SAFETY: a path as a C string; -1 leaves an id as it is
                let r = unsafe { libc::lchown(c.as_ptr(), u.map(|x| x as libc::uid_t).unwrap_or(u32::MAX), g.map(|x| x as libc::gid_t).unwrap_or(u32::MAX)) };
                if r == 0 { Ok(()) } else { Err(std::io::Error::last_os_error().to_string()) }
            }
            Backend::Command { remote, spec } => sh(&expand(
                Self::cmd(spec, "chown", remote)?,
                &[("remote", remote), ("path", path), ("user", user.unwrap_or("")), ("group", group.unwrap_or(""))],
            ))
            .map(|_| ()),
            Backend::Ftp { .. } | Backend::Rclone { .. } => Err("this engine cannot change the owner — use the `sftp` engine for it".into()),
        }
    }

    /// Make a symbolic link `path` that points at `target` (the text stored in the link).
    pub fn symlink(&self, target: &str, path: &str) -> Result<(), String> {
        match self {
            Backend::Sftp { name, def } => crate::sftp::symlink(name, def, target, path),
            Backend::Mount { root } => std::os::unix::fs::symlink(target, root.join(rel(path))).map_err(|e| e.to_string()),
            Backend::Command { remote, spec } => {
                sh(&expand(Self::cmd(spec, "symlink", remote)?, &[("remote", remote), ("path", path), ("target", target)])).map(|_| ())
            }
            Backend::Ftp { .. } | Backend::Rclone { .. } => Err("this engine cannot make symbolic links — use the `sftp` engine for it".into()),
        }
    }

    /// The users and groups of the remote machine, read from its `/etc/passwd` and `/etc/group` through the same engine.
    pub fn users(&self) -> Result<(Vec<User>, Vec<Group>), String> {
        if let Backend::Command { remote, spec } = self
            && let Some(c) = spec["users"].as_str().filter(|c| !c.is_empty())
        {
            // your own engine may print them: `{"users":[{"name","uid","gid"}],"groups":[{"name","gid","members"}]}`
            let out = sh(&expand(c, &[("remote", remote)]))?;
            let v: Value = serde_json::from_slice(&out).map_err(|e| format!("`users`: {e}"))?;
            let users = v["users"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|u| {
                            Some(User {
                                name: u["name"].as_str()?.into(),
                                uid: u["uid"].as_u64()? as u32,
                                gid: u["gid"].as_u64().unwrap_or(0) as u32,
                                real: u["real"].as_bool().unwrap_or(true),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let groups = v["groups"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|g| {
                            Some(Group {
                                name: g["name"].as_str()?.into(),
                                gid: g["gid"].as_u64()? as u32,
                                members: g["members"].as_array().map(|m| m.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default(),
                                real: g["real"].as_bool().unwrap_or(true),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            return Ok((users, groups));
        }
        let passwd = self.cat("/etc/passwd", 4 << 20).map_err(|e| format!("/etc/passwd: {e}"))?;
        let group = self.cat("/etc/group", 4 << 20).map_err(|e| format!("/etc/group: {e}"))?;
        Ok((parse_passwd(&String::from_utf8_lossy(&passwd)), parse_group(&String::from_utf8_lossy(&group))))
    }

    /// Every entry under `path`, depth first, as (path relative to `path`, is a directory): for a finder. At most `limit`.
    pub fn walk(&self, path: &str, limit: usize, depth: usize) -> Result<Vec<(String, bool)>, String> {
        let mut out: Vec<(String, bool)> = Vec::new();
        self.walk_each(path, limit, depth, |p, d| out.push((p.to_string(), d)))?;
        Ok(out)
    }

    /// [`Backend::walk`], each entry given to `each` as soon as it is found (a finder shows them while the walk goes on). Returns how many.
    pub fn walk_each(&self, path: &str, limit: usize, depth: usize, mut each: impl FnMut(&str, bool)) -> Result<usize, String> {
        let mut n = 0usize;
        let mut stack: Vec<(String, String, usize)> = vec![(path.to_string(), String::new(), 0)];
        while let Some((dir, prefix, d)) = stack.pop() {
            let mut entries = match self.list(&dir) {
                Ok(e) => e,
                // the top must be readable; one that is not, below it, is skipped
                Err(e) if d == 0 => return Err(e),
                Err(_) => continue,
            };
            entries.sort_by(|a, b| b.name.cmp(&a.name));
            for e in entries {
                let rel_path = if prefix.is_empty() { e.name.clone() } else { format!("{prefix}/{}", e.name) };
                each(&rel_path, e.dir);
                n += 1;
                if n >= limit {
                    return Ok(n);
                }
                // a link to a directory is listed, not walked (no loops)
                if e.dir && e.link.is_none() && d + 1 < depth {
                    stack.push((format!("{}/{}", dir.trim_end_matches('/'), e.name), rel_path, d + 1));
                }
            }
        }
        Ok(n)
    }

    /// The first `limit` bytes of a file.
    pub fn cat(&self, path: &str, limit: u64) -> Result<Vec<u8>, String> {
        match self {
            Backend::Rclone { remote } => run("rclone", &["cat", "--count", &limit.to_string(), &Self::target(remote, path)]),
            Backend::Sftp { name, def } => crate::sftp::cat(name, def, path, limit),
            Backend::Ftp { name, def } => crate::ftp::cat(name, def, path, limit),
            Backend::Mount { root } => {
                let f = std::fs::File::open(root.join(rel(path))).map_err(|e| e.to_string())?;
                let mut buf = Vec::new();
                f.take(limit).read_to_end(&mut buf).map_err(|e| e.to_string())?;
                Ok(buf)
            }
            Backend::Command { remote, spec } => {
                let mut b = sh(&expand(Self::cmd(spec, "cat", remote)?, &[("remote", remote), ("path", path), ("limit", &limit.to_string())]))?;
                b.truncate(limit as usize);
                Ok(b)
            }
        }
    }

    /// Copy a file or a directory between the remote and the local disk; `progress(done, total)` as bytes move
    /// (`total` 0: not known).
    pub fn transfer(&self, way: Way, path: &str, local: &Path, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
        match self {
            Backend::Rclone { remote } => {
                let (remote_side, local_side) = (Self::target(remote, path), local.to_string_lossy().into_owned());
                let (src, dst) = if way == Way::Get { (remote_side, local_side) } else { (local_side, remote_side) };
                rclone_copy(&src, &dst, progress)
            }
            Backend::Sftp { name, def } => crate::sftp::transfer(name, def, way == Way::Get, path, local, progress),
            Backend::Ftp { name, def } => crate::ftp::transfer(name, def, way == Way::Get, path, local, progress),
            Backend::Mount { root } => {
                let remote_side = root.join(rel(path));
                let (src, dst) = if way == Way::Get { (remote_side, local.to_path_buf()) } else { (local.to_path_buf(), remote_side) };
                let total = tree_size(&src);
                let mut done = 0;
                copy_tree(&src, &dst, &mut done, total, progress).map_err(|e| e.to_string())
            }
            Backend::Command { remote, spec } => {
                let key = if way == Way::Get { "get" } else { "put" };
                let l = local.to_string_lossy();
                sh(&expand(Self::cmd(spec, key, remote)?, &[("remote", remote), ("path", path), ("local", &l)])).map(|_| ())
            }
        }
    }
}

/// Run a program; its standard output, or the text of its error.
fn run(prog: &str, args: &[&str]) -> Result<Vec<u8>, String> {
    let o = Command::new(prog).args(args).stdin(Stdio::null()).output().map_err(|e| format!("{prog}: {e}"))?;
    if o.status.success() {
        Ok(o.stdout)
    } else {
        let err = reason(&o.stderr);
        Err(if err.is_empty() { format!("`{prog}` failed ({})", o.status) } else { err })
    }
}

/// `rclone copyto src dst`, its progress read from the JSON log.
fn rclone_copy(src: &str, dst: &str, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new("rclone");
    cmd.args(["copyto", src, dst, "--use-json-log", "--stats", "300ms", "--stats-log-level", "NOTICE"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // SAFETY: only prctl between fork and exec: rclone dies with its parent (a cancelled transfer)
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| format!("rclone: {e}"))?;
    let mut errors: Vec<String> = Vec::new();
    if let Some(err) = child.stderr.take() {
        for line in std::io::BufReader::new(err).lines().map_while(Result::ok) {
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            if let Some(s) = v.get("stats") {
                progress(s["bytes"].as_u64().unwrap_or(0), s["totalBytes"].as_u64().unwrap_or(0));
            } else if matches!(v["level"].as_str(), Some("error") | Some("critical")) {
                errors.push(v["msg"].as_str().unwrap_or("").to_string());
            }
        }
    }
    let st = child.wait().map_err(|e| e.to_string())?;
    if st.success() { Ok(()) } else { Err(errors.last().cloned().unwrap_or_else(|| format!("rclone failed ({st})"))) }
}

fn tree_size(p: &Path) -> u64 {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => std::fs::read_dir(p).map(|rd| rd.flatten().map(|e| tree_size(&e.path())).sum()).unwrap_or(0),
        Ok(m) => m.len(),
        Err(_) => 0,
    }
}

fn copy_tree(src: &Path, dst: &Path, done: &mut u64, total: u64, progress: &mut dyn FnMut(u64, u64)) -> std::io::Result<()> {
    let md = std::fs::symlink_metadata(src)?;
    if md.is_dir() {
        std::fs::create_dir_all(dst)?;
        for e in std::fs::read_dir(src)? {
            let e = e?;
            copy_tree(&e.path(), &dst.join(e.file_name()), done, total, progress)?;
        }
        return Ok(());
    }
    if md.file_type().is_symlink() {
        let _ = std::fs::remove_file(dst);
        return std::os::unix::fs::symlink(std::fs::read_link(src)?, dst);
    }
    if let Some(p) = dst.parent() {
        std::fs::create_dir_all(p)?;
    }
    let mut r = std::fs::File::open(src)?;
    let mut w = std::fs::File::create(dst)?;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        w.write_all(&buf[..n])?;
        *done += n as u64;
        progress(*done, total);
    }
    Ok(())
}

/// The remotes `rclone listremotes` knows (without the colon).
pub fn rclone_remotes() -> Vec<String> {
    if !lvim_fuzzy_plugin::have("rclone") {
        return Vec::new();
    }
    run("rclone", &["listremotes"])
        .map(|o| String::from_utf8_lossy(&o).lines().map(|l| l.trim().trim_end_matches(':').to_string()).filter(|l| !l.is_empty()).collect())
        .unwrap_or_default()
}
