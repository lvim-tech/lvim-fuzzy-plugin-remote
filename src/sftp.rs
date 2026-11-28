//! The `sftp` engine: SFTP over SSH with libssh2 (the `ssh2` crate). One connection per remote lives as long as the plugin
//! process does; a dead one is made again on the next call.
//!
//! The host is a name `ssh` knows (`~/.ssh/config`: `ssh -G <host>` gives the real host name, the port, the user and the
//! identity files) or a plain host name; `host`, `port`, `user`, `key`, `password`, `passphrase` in the remote's entry
//! override what `ssh -G` says. Authentication: the ssh-agent, then the key files, then the password. The host key must be
//! in `~/.ssh/known_hosts` (connect once with `ssh` to put it there; `strict_host_key = false` accepts an unknown host).
//! A host behind a `ProxyJump` / `ProxyCommand` cannot be reached this way: use the `mount` or `rclone` engine for it.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::Value;
use ssh2::{CheckResult, KnownHostFileKind, Session, Sftp};

use crate::engine::Entry;

/// A live connection.
pub struct Conn {
    /// Kept alive: the SFTP channel lives in the session.
    _session: Session,
    sftp: Sftp,
    /// The home directory (what `~` and an empty path mean).
    home: String,
}

type Shared = Arc<Mutex<Conn>>;

fn cache() -> &'static Mutex<HashMap<String, Shared>> {
    static C: OnceLock<Mutex<HashMap<String, Shared>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// What `ssh -G host` knows: the host name, port, user, identity files; and whether a jump host is in the way.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct SshConfig {
    pub hostname: Option<String>,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub identity: Vec<String>,
    pub known_hosts: Vec<String>,
    pub proxied: bool,
}

/// Read the output of `ssh -G`.
pub fn parse_ssh_g(text: &str) -> SshConfig {
    let mut c = SshConfig::default();
    for l in text.lines() {
        let Some((k, v)) = l.split_once(' ') else { continue };
        let v = v.trim();
        match k.to_ascii_lowercase().as_str() {
            "hostname" => c.hostname = Some(v.to_string()),
            "port" => c.port = v.parse().ok(),
            "user" => c.user = Some(v.to_string()),
            "identityfile" => c.identity.push(v.to_string()),
            "userknownhostsfile" => c.known_hosts.extend(v.split_whitespace().map(str::to_string)),
            "proxyjump" | "proxycommand" if v != "none" => c.proxied = true,
            _ => {}
        }
    }
    c
}

fn ssh_g(host: &str) -> SshConfig {
    std::process::Command::new("ssh")
        .args(["-G", host])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| parse_ssh_g(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default()
}

fn home_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

fn tilde(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(r) => home_dir().join(r),
        None if p == "~" => home_dir(),
        None => PathBuf::from(p),
    }
}

fn connect(name: &str, def: &Value) -> Result<Conn, String> {
    let host_arg = def["host"].as_str().unwrap_or(name);
    let g = ssh_g(host_arg);
    if g.proxied {
        return Err(format!("remote `{name}`: `{host_arg}` goes through a ProxyJump / ProxyCommand — use the `mount` (sshfs) or `rclone` engine for it"));
    }
    let hostname =
        def["host"].as_str().map(|h| g.hostname.clone().unwrap_or_else(|| h.to_string())).or(g.hostname.clone()).unwrap_or_else(|| host_arg.to_string());
    let port = def["port"].as_u64().map(|p| p as u16).or(g.port).unwrap_or(22);
    let user = def["user"].as_str().map(str::to_string).or(g.user.clone()).or_else(|| std::env::var("USER").ok()).unwrap_or_default();
    let timeout = Duration::from_secs(def["connect_timeout"].as_u64().unwrap_or(8));
    let addr = (hostname.as_str(), port).to_socket_addrs().map_err(|e| format!("{hostname}: {e}"))?.next().ok_or_else(|| format!("{hostname}: no address"))?;
    let tcp = TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("{hostname}:{port}: {e}"))?;
    let _ = tcp.set_nodelay(true);
    let mut sess = Session::new().map_err(|e| e.to_string())?;
    sess.set_tcp_stream(tcp);
    sess.set_timeout(30_000);
    sess.handshake().map_err(|e| format!("{hostname}: {e}"))?;
    check_host_key(&sess, &hostname, port, &g, def)?;
    authenticate(&sess, &user, &g, def).map_err(|e| format!("{user}@{hostname}: {e}"))?;
    let sftp = sess.sftp().map_err(|e| format!("{hostname}: no SFTP subsystem: {e}"))?;
    let home = sftp.realpath(Path::new(".")).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "/".into());
    Ok(Conn { _session: sess, sftp, home })
}

fn check_host_key(sess: &Session, host: &str, port: u16, g: &SshConfig, def: &Value) -> Result<(), String> {
    let mut kh = sess.known_hosts().map_err(|e| e.to_string())?;
    let files: Vec<PathBuf> =
        if g.known_hosts.is_empty() { vec![home_dir().join(".ssh/known_hosts")] } else { g.known_hosts.iter().map(|f| tilde(f)).collect() };
    for f in files.iter().filter(|f| f.exists()) {
        let _ = kh.read_file(f, KnownHostFileKind::OpenSSH);
    }
    let Some((key, _)) = sess.host_key() else { return Err(format!("{host}: no host key")) };
    match kh.check_port(host, port, key) {
        CheckResult::Match => Ok(()),
        CheckResult::Mismatch => Err(format!("{host}: the host key CHANGED since it was stored in known_hosts (refusing to connect)")),
        // only a host that is simply not known yet is let through (a check that FAILED is no answer)
        CheckResult::NotFound if def["strict_host_key"].as_bool() == Some(false) => Ok(()),
        CheckResult::NotFound => Err(format!("{host}: the host key is not in known_hosts — connect once with `ssh {host}` to store it")),
        CheckResult::Failure => Err(format!("{host}: the host key could not be checked")),
    }
}

/// A base64 text as bytes (the key blob of a `.pub` file); invalid characters end it.
fn unbase64(s: &str) -> Vec<u8> {
    let val = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes() {
        let Some(v) = val(c) else { break };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

/// The public key blob of a private key file (from its `.pub` next to it).
fn pub_blob(key: &Path) -> Option<Vec<u8>> {
    let text = std::fs::read_to_string(format!("{}.pub", key.display())).ok()?;
    let b64 = text.split_whitespace().nth(1)?;
    let v = unbase64(b64);
    (!v.is_empty()).then_some(v)
}

/// Let the ssh-agent log in: with the keys this connection means (their blobs) first and only them when the agent has one of them
/// (a server counts every refused key, six are too many), else with the first few the agent has. True when it worked.
fn try_agent(sess: &Session, user: &str, wanted: &[Vec<u8>]) -> bool {
    let Ok(mut agent) = sess.agent() else { return false };
    if agent.connect().is_err() || agent.list_identities().is_err() {
        return false;
    }
    let Ok(ids) = agent.identities() else { return false };
    let matching: Vec<_> = ids.iter().filter(|i| wanted.iter().any(|w| w.as_slice() == i.blob())).collect();
    let order: Vec<_> = if matching.is_empty() { ids.iter().take(4).collect() } else { matching };
    order.into_iter().any(|id| agent.userauth(user, id).is_ok() && sess.authenticated())
}

/// Is the private key at `path` locked with a passphrase? A PEM key says so in its header, an OpenSSH one names its cipher in the first
/// bytes of its body (`none` when it is not).
fn key_encrypted(path: &Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else { return false };
    let text = String::from_utf8_lossy(&bytes);
    if text.contains("ENCRYPTED") {
        return true;
    }
    if text.contains("BEGIN OPENSSH PRIVATE KEY") {
        let body: String = text.lines().filter(|l| !l.starts_with("-----")).collect();
        let raw = unbase64(&body);
        let magic = b"openssh-key-v1\0";
        if raw.starts_with(magic) && raw.len() >= magic.len() + 4 {
            let rest = &raw[magic.len()..];
            let n = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
            if rest.len() >= 4 + n {
                return &rest[4..4 + n] != b"none";
            }
        }
    }
    false
}

/// Ask for the passphrase of a locked key with the prompt of this machine and log in with it: the key goes to the ssh-agent (`ssh-add`
/// reads every format), so nobody is asked again; without an agent the passphrase is kept in this process. `Ok(false)`: it did not log in.
fn unlock(sess: &Session, user: &str, def: &Value, k: &Path, shown: &str, wanted: &[Vec<u8>]) -> Result<bool, String> {
    let pp = crate::askpass::passphrase(def, shown).map_err(|why| format!("the key {shown} is locked and its passphrase was not given ({why})"))?;
    if crate::askpass::add_to_agent(shown, &pp) && try_agent(sess, user, wanted) {
        return Ok(true);
    }
    let public = PathBuf::from(format!("{shown}.pub"));
    let public = public.exists().then_some(public);
    if sess.userauth_pubkey_file(user, public.as_deref(), k, Some(&pp)).is_ok() && sess.authenticated() {
        // no agent to hold it: kept in this process only
        crate::askpass::remember(shown, &pp);
        return Ok(true);
    }
    Err(format!("the passphrase of {shown} was not right (or the key cannot be read)"))
}

fn authenticate(sess: &Session, user: &str, g: &SshConfig, def: &Value) -> Result<(), String> {
    let keys: Vec<PathBuf> = match def["key"].as_str() {
        Some(k) => vec![tilde(k)],
        None => g.identity.iter().map(|k| tilde(k)).collect(),
    };
    let wanted: Vec<Vec<u8>> = keys.iter().filter_map(|k| pub_blob(k)).collect();
    let mut tried: Vec<String> = Vec::new();
    // 1. the key is active already (the agent has it): in at once
    if try_agent(sess, user, &wanted) {
        return Ok(());
    }
    tried.push("the ssh-agent".into());
    // 2. the key files; one that is locked asks for its passphrase with the prompt of this machine, the agent is given the key
    //    so nobody is asked again, and nothing is written down
    for k in keys.iter().filter(|k| k.exists()) {
        let shown = k.display().to_string();
        let configured = def["passphrase"].as_str();
        // a locked key is known by its file (libssh2 cannot read every format and then says nothing of a passphrase): it is asked for first
        if configured.is_none() && key_encrypted(k) {
            if unlock(sess, user, def, k, &shown, &wanted)? {
                return Ok(());
            }
            tried.push(shown);
            continue;
        }
        match sess.userauth_pubkey_file(user, None, k, configured) {
            Ok(()) if sess.authenticated() => return Ok(()),
            Ok(()) => {}
            Err(e) if configured.is_none() && e.message().to_lowercase().contains("passphrase") => {
                if unlock(sess, user, def, k, &shown, &wanted)? {
                    return Ok(());
                }
            }
            // a format libssh2 cannot read (and no passphrase in it): ssh-add reads every format, and gives the key to the agent
            Err(e) if e.message().to_lowercase().contains("unsupported") => {
                if crate::askpass::add_to_agent(&shown, "") && try_agent(sess, user, &wanted) {
                    return Ok(());
                }
                tried.push(format!("{shown}: {}", e.message()));
                continue;
            }
            Err(e) => {
                tried.push(format!("{shown}: {}", e.message()));
                continue;
            }
        }
        tried.push(shown);
    }
    if let Some(pw) = def["password"].as_str() {
        if sess.userauth_password(user, pw).is_ok() && sess.authenticated() {
            return Ok(());
        }
        tried.push("the password".into());
    }
    Err(format!("authentication failed (tried {})", tried.join(", ")))
}

/// Close the connection of `name` (the next call makes a new one).
pub fn forget(name: &str) {
    if let Ok(mut m) = cache().lock() {
        m.remove(name);
    }
}

/// One connection is made at a time for a name: a second call waits for the first one's (a passphrase is asked once, not once per call).
fn connecting(name: &str) -> Arc<Mutex<()>> {
    static L: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    let m = L.get_or_init(|| Mutex::new(HashMap::new()));
    let mut m = m.lock().unwrap_or_else(|e| e.into_inner());
    m.entry(name.to_string()).or_default().clone()
}

/// The connection of `name`, made on first use.
fn conn(name: &str, def: &Value) -> Result<Shared, String> {
    if let Some(c) = cache().lock().map_err(|e| e.to_string())?.get(name) {
        return Ok(c.clone());
    }
    let lock = connecting(name);
    let _one_at_a_time = lock.lock().unwrap_or_else(|e| e.into_inner());
    // the call that was ahead may have made it
    if let Some(c) = cache().lock().map_err(|e| e.to_string())?.get(name) {
        return Ok(c.clone());
    }
    let c = Arc::new(Mutex::new(connect(name, def)?));
    cache().lock().map_err(|e| e.to_string())?.insert(name.to_string(), c.clone());
    Ok(c)
}

/// What an operation on a connection can fail with.
pub enum Fail {
    Ssh(ssh2::Error),
    Other(String),
}

impl From<ssh2::Error> for Fail {
    fn from(e: ssh2::Error) -> Fail {
        Fail::Ssh(e)
    }
}

impl From<std::io::Error> for Fail {
    fn from(e: std::io::Error) -> Fail {
        Fail::Other(e.to_string())
    }
}

/// Run `f` on the connection; when the connection is dead, make it again and run `f` once more.
pub fn with<T>(name: &str, def: &Value, mut f: impl FnMut(&Conn) -> Result<T, Fail>) -> Result<T, String> {
    for attempt in 0..2 {
        let c = conn(name, def)?;
        let guard = c.lock().map_err(|e| e.to_string())?;
        match f(&guard) {
            Ok(v) => return Ok(v),
            Err(Fail::Other(m)) => return Err(m),
            Err(Fail::Ssh(e)) => {
                // a dead session (not a missing file): drop it, once
                let dead = matches!(e.code(), ssh2::ErrorCode::Session(_));
                drop(guard);
                if dead && attempt == 0 {
                    if let Ok(mut m) = cache().lock() {
                        m.remove(name);
                    }
                    continue;
                }
                return Err(e.message().to_string());
            }
        }
    }
    Err("the connection could not be made again".into())
}

fn abs(c: &Conn, path: &str) -> PathBuf {
    match path {
        "" | "~" | "." => PathBuf::from(&c.home),
        p => match p.strip_prefix("~/") {
            Some(r) => PathBuf::from(&c.home).join(r),
            None => PathBuf::from(p),
        },
    }
}

const S_IFMT: u32 = 0o170000;
const S_IFLNK: u32 = 0o120000;

fn entry_of(c: &Conn, path: &Path, st: &ssh2::FileStat) -> Entry {
    let perm = st.perm.unwrap_or(0);
    let is_link = perm & S_IFMT == S_IFLNK;
    let link = if is_link { c.sftp.readlink(path).ok().map(|t| t.to_string_lossy().into_owned()) } else { None };
    // a link is shown as what it points to (a directory is entered like one)
    let dir = if is_link { c.sftp.stat(path).map(|s| s.is_dir()).unwrap_or(false) } else { st.is_dir() };
    Entry {
        name: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        dir,
        size: st.size.unwrap_or(0),
        mtime: st.mtime.unwrap_or(0) as i64,
        mode: st.perm.map(|p| p & 0o7777),
        uid: st.uid,
        gid: st.gid,
        link,
    }
}

/// The entries of a directory, and its canonical path (the one the tool should show: `~` is the home).
pub fn list(name: &str, def: &Value, path: &str) -> Result<(Vec<Entry>, String), String> {
    with(name, def, |c| {
        let dir = abs(c, path);
        let v = c.sftp.readdir(&dir)?;
        let entries =
            v.iter().filter(|(p, _)| !matches!(p.file_name().and_then(|n| n.to_str()), Some(".") | Some(".."))).map(|(p, st)| entry_of(c, p, st)).collect();
        Ok((entries, dir.to_string_lossy().into_owned()))
    })
}

pub fn stat(name: &str, def: &Value, path: &str) -> Result<Option<Entry>, String> {
    with(name, def, |c| {
        let p = abs(c, path);
        match c.sftp.lstat(&p) {
            Ok(st) => Ok(Some(entry_of(c, &p, &st))),
            Err(e) if matches!(e.code(), ssh2::ErrorCode::SFTP(2)) => Ok(None),
            Err(e) => Err(e.into()),
        }
    })
}

fn mkdir_all(c: &Conn, p: &Path) -> Result<(), ssh2::Error> {
    if c.sftp.stat(p).map(|s| s.is_dir()).unwrap_or(false) {
        return Ok(());
    }
    if let Some(parent) = p.parent().filter(|x| !x.as_os_str().is_empty() && *x != Path::new("/")) {
        mkdir_all(c, parent)?;
    }
    c.sftp.mkdir(p, 0o755)
}

pub fn mkdir(name: &str, def: &Value, path: &str) -> Result<(), String> {
    with(name, def, |c| Ok(mkdir_all(c, &abs(c, path))?))
}

fn rm_all(c: &Conn, p: &Path, dir: bool) -> Result<(), ssh2::Error> {
    if !dir {
        return c.sftp.unlink(p);
    }
    for (child, st) in c.sftp.readdir(p)? {
        if matches!(child.file_name().and_then(|n| n.to_str()), Some(".") | Some("..")) {
            continue;
        }
        // a link is removed, not followed
        let is_link = st.perm.unwrap_or(0) & S_IFMT == S_IFLNK;
        rm_all(c, &child, st.is_dir() && !is_link)?;
    }
    c.sftp.rmdir(p)
}

pub fn rm(name: &str, def: &Value, path: &str, dir: bool) -> Result<(), String> {
    with(name, def, |c| Ok(rm_all(c, &abs(c, path), dir)?))
}

pub fn chmod(name: &str, def: &Value, path: &str, mode: u32) -> Result<(), String> {
    with(name, def, |c| {
        let stat = ssh2::FileStat { size: None, uid: None, gid: None, perm: Some(mode), atime: None, mtime: None };
        Ok(c.sftp.setstat(&abs(c, path), stat)?)
    })
}

pub fn chown(name: &str, def: &Value, path: &str, uid: Option<u32>, gid: Option<u32>) -> Result<(), String> {
    with(name, def, |c| {
        let p = abs(c, path);
        // the server wants both ids: the one not given stays what it is
        let cur = c.sftp.lstat(&p)?;
        let stat = ssh2::FileStat {
            size: None,
            uid: Some(uid.or(cur.uid).unwrap_or(0)),
            gid: Some(gid.or(cur.gid).unwrap_or(0)),
            perm: None,
            atime: None,
            mtime: None,
        };
        Ok(c.sftp.setstat(&p, stat)?)
    })
}

pub fn symlink(name: &str, def: &Value, target: &str, path: &str) -> Result<(), String> {
    with(name, def, |c| Ok(c.sftp.symlink(Path::new(target), &abs(c, path))?))
}

pub fn mv(name: &str, def: &Value, from: &str, to: &str) -> Result<(), String> {
    with(name, def, |c| Ok(c.sftp.rename(&abs(c, from), &abs(c, to), None)?))
}

pub fn cat(name: &str, def: &Value, path: &str, limit: u64) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    with(name, def, |c| {
        out.clear();
        let f = c.sftp.open(abs(c, path))?;
        f.take(limit).read_to_end(&mut out)?;
        Ok(())
    })?;
    Ok(out)
}

fn tree_size_remote(c: &Conn, p: &Path) -> u64 {
    match c.sftp.stat(p) {
        Ok(st) if st.is_dir() => c.sftp.readdir(p).map(|v| v.iter().map(|(ch, _)| tree_size_remote(c, ch)).sum()).unwrap_or(0),
        Ok(st) => st.size.unwrap_or(0),
        Err(_) => 0,
    }
}

fn get_tree(c: &Conn, src: &Path, dst: &Path, done: &mut u64, total: u64, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
    let st = c.sftp.stat(src).map_err(|e| e.message().to_string())?;
    if st.is_dir() {
        std::fs::create_dir_all(dst).map_err(|e| e.to_string())?;
        for (child, _) in c.sftp.readdir(src).map_err(|e| e.message().to_string())? {
            let n = child.file_name().map(|n| n.to_os_string()).unwrap_or_default();
            if n == "." || n == ".." {
                continue;
            }
            get_tree(c, &child, &dst.join(n), done, total, progress)?;
        }
        return Ok(());
    }
    if let Some(p) = dst.parent() {
        std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    let mut r = c.sftp.open(src).map_err(|e| e.message().to_string())?;
    let mut w = std::fs::File::create(dst).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = r.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        w.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        *done += n as u64;
        progress(*done, total);
    }
    Ok(())
}

fn put_tree(c: &Conn, src: &Path, dst: &Path, done: &mut u64, total: u64, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
    let md = std::fs::metadata(src).map_err(|e| format!("{}: {e}", src.display()))?;
    if md.is_dir() {
        mkdir_all(c, dst).map_err(|e| e.message().to_string())?;
        for e in std::fs::read_dir(src).map_err(|e| e.to_string())?.flatten() {
            put_tree(c, &e.path(), &dst.join(e.file_name()), done, total, progress)?;
        }
        return Ok(());
    }
    if let Some(p) = dst.parent().filter(|x| !x.as_os_str().is_empty()) {
        mkdir_all(c, p).map_err(|e| e.message().to_string())?;
    }
    let mut r = std::fs::File::open(src).map_err(|e| e.to_string())?;
    let mut w = c.sftp.create(dst).map_err(|e| e.message().to_string())?;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = r.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        w.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        *done += n as u64;
        progress(*done, total);
    }
    Ok(())
}

/// Copy a file or a tree from the remote (`get`) or to it.
pub fn transfer(name: &str, def: &Value, get: bool, path: &str, local: &Path, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
    let c = conn(name, def)?;
    let g = c.lock().map_err(|e| e.to_string())?;
    let remote = abs(&g, path);
    let mut done = 0;
    if get {
        let total = tree_size_remote(&g, &remote);
        get_tree(&g, &remote, local, &mut done, total, progress)
    } else {
        let total = local_size(local);
        put_tree(&g, local, &remote, &mut done, total, progress)
    }
}

fn local_size(p: &Path) -> u64 {
    match std::fs::metadata(p) {
        Ok(m) if m.is_dir() => std::fs::read_dir(p).map(|rd| rd.flatten().map(|e| local_size(&e.path())).sum()).unwrap_or(0),
        Ok(m) => m.len(),
        Err(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_g_is_read() {
        let c = parse_ssh_g(
            "host work\nhostname work.example.org\nport 2222\nuser me\nidentityfile ~/.ssh/id_a\nidentityfile ~/.ssh/id_b\nuserknownhostsfile ~/.ssh/known_hosts ~/.ssh/known_hosts2\nproxyjump none\n",
        );
        assert_eq!(c.hostname.as_deref(), Some("work.example.org"));
        assert_eq!((c.port, c.user.as_deref()), (Some(2222), Some("me")));
        assert_eq!(c.identity, vec!["~/.ssh/id_a", "~/.ssh/id_b"]);
        assert_eq!(c.known_hosts.len(), 2);
        assert!(!c.proxied);
        assert!(parse_ssh_g("proxyjump bastion\n").proxied);
        assert!(parse_ssh_g("proxycommand ssh -W %h:%p x\n").proxied);
    }

    #[test]
    fn a_public_key_file_is_read_to_its_blob() {
        // "AAAA" is three zero bytes in base64; the type and the comment around it are not part of the blob
        assert_eq!(unbase64("AAAA"), vec![0, 0, 0]);
        assert_eq!(unbase64("TWFu"), b"Man".to_vec());
        assert_eq!(unbase64("TWE="), b"Ma".to_vec());
        let d = lvim_fuzzy_plugin::testutil::TempDir::new("lvim-remote-pub", "t");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("k.pub"), "ssh-ed25519 TWFu comment\n").unwrap();
        assert_eq!(pub_blob(&d.join("k")), Some(b"Man".to_vec()));
        assert_eq!(pub_blob(&d.join("none")), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_host_that_cannot_be_reached_is_an_error_not_a_hang() {
        // nothing listens on this port of the loopback
        let e = connect("t", &serde_json::json!({"host": "127.0.0.1", "port": 1, "connect_timeout": 2})).err().unwrap();
        assert!(e.contains("127.0.0.1"), "{e}");
    }
}
