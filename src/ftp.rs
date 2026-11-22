//! The `ftp` engine: plain FTP (the `suppaftp` crate). One connection per remote lives as long as the plugin process does; a
//! dead one is made again on the next call. FTP over TLS is not served here: use the `rclone` engine for an FTPS server.
//!
//! The remote's entry: `host`, `port` (21), `user` (`anonymous`), `password`.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::ToSocketAddrs;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

use serde_json::Value;
use suppaftp::list::File as Listed;
use suppaftp::{FtpError, FtpStream};

use crate::engine::Entry;

type Shared = Arc<Mutex<FtpStream>>;

fn cache() -> &'static Mutex<HashMap<String, Shared>> {
    static C: OnceLock<Mutex<HashMap<String, Shared>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

fn connect(name: &str, def: &Value) -> Result<FtpStream, String> {
    let host = def["host"].as_str().unwrap_or(name);
    let port = def["port"].as_u64().unwrap_or(21) as u16;
    let addr = (host, port).to_socket_addrs().map_err(|e| format!("{host}: {e}"))?.next().ok_or_else(|| format!("{host}: no address"))?;
    let mut ftp = FtpStream::connect_timeout(addr, Duration::from_secs(def["connect_timeout"].as_u64().unwrap_or(8))).map_err(|e| format!("{host}:{port}: {e}"))?;
    let user = def["user"].as_str().unwrap_or("anonymous");
    let pass = def["password"].as_str().unwrap_or("anonymous@");
    ftp.login(user, pass).map_err(|e| format!("{host}: login as {user}: {e}"))?;
    ftp.transfer_type(suppaftp::types::FileType::Binary).map_err(|e| e.to_string())?;
    Ok(ftp)
}

/// Close the connection of `name` (the next call makes a new one).
pub fn forget(name: &str) {
    if let Ok(mut m) = cache().lock() {
        if let Some(c) = m.remove(name) {
            if let Ok(mut f) = c.lock() {
                let _ = f.quit();
            }
        }
    }
}

fn conn(name: &str, def: &Value) -> Result<Shared, String> {
    if let Some(c) = cache().lock().map_err(|e| e.to_string())?.get(name) {
        return Ok(c.clone());
    }
    let c = Arc::new(Mutex::new(connect(name, def)?));
    cache().lock().map_err(|e| e.to_string())?.insert(name.to_string(), c.clone());
    Ok(c)
}

/// Run `f` on the connection; when the connection is dead, make it again and run `f` once more.
fn with<T>(name: &str, def: &Value, mut f: impl FnMut(&mut FtpStream) -> Result<T, FtpError>) -> Result<T, String> {
    for attempt in 0..2 {
        let c = conn(name, def)?;
        let mut guard = c.lock().map_err(|e| e.to_string())?;
        match f(&mut guard) {
            Ok(v) => return Ok(v),
            Err(e) => {
                // a lost connection (not a refusal of the server): drop it, once
                let lost = matches!(e, FtpError::ConnectionError(_));
                drop(guard);
                if lost && attempt == 0 {
                    if let Ok(mut m) = cache().lock() {
                        m.remove(name);
                    }
                    continue;
                }
                return Err(e.to_string());
            }
        }
    }
    Err("the connection could not be made again".into())
}

fn entry_of(f: &Listed) -> Entry {
    Entry {
        name: f.name().to_string(),
        dir: f.is_directory(),
        size: f.size() as u64,
        mtime: f.modified().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0),
        mode: None,
        uid: f.uid(),
        gid: f.gid(),
        link: f.symlink().map(|p| p.to_string_lossy().into_owned()),
    }
}

fn parse(lines: &[String]) -> Vec<Entry> {
    lines.iter().filter_map(|l| Listed::try_from(l.as_str()).ok()).filter(|f| f.name() != "." && f.name() != "..").map(|f| entry_of(&f)).collect()
}

fn dir_arg(path: &str) -> Option<&str> {
    if path.is_empty() { None } else { Some(path) }
}

pub fn list(name: &str, def: &Value, path: &str) -> Result<Vec<Entry>, String> {
    with(name, def, |c| c.list(dir_arg(path))).map(|l| parse(&l))
}

pub fn stat(name: &str, def: &Value, path: &str) -> Result<Option<Entry>, String> {
    let trimmed = path.trim_end_matches('/');
    let (parent, base) = match trimmed.rsplit_once('/') {
        Some((p, b)) => (if p.is_empty() { "/" } else { p }, b),
        None => ("", trimmed),
    };
    Ok(list(name, def, parent)?.into_iter().find(|e| e.name == base))
}

pub fn mkdir(name: &str, def: &Value, path: &str) -> Result<(), String> {
    // the parents first, as `mkdir -p`
    let mut so_far = String::new();
    for part in path.split('/').filter(|p| !p.is_empty()) {
        so_far = format!("{so_far}/{part}");
        let p = if path.starts_with('/') { so_far.clone() } else { so_far.trim_start_matches('/').to_string() };
        // an existing directory is not an error
        let _ = with(name, def, |c| c.mkdir(&p));
    }
    stat(name, def, path)?.filter(|e| e.dir).map(|_| ()).ok_or_else(|| format!("{path}: the directory could not be made"))
}

fn rm_all(c: &mut FtpStream, path: &str, dir: bool) -> Result<(), FtpError> {
    if !dir {
        return c.rm(path);
    }
    for l in c.list(Some(path))? {
        let Ok(f) = Listed::try_from(l.as_str()) else { continue };
        if f.name() == "." || f.name() == ".." {
            continue;
        }
        rm_all(c, &format!("{}/{}", path.trim_end_matches('/'), f.name()), f.is_directory())?;
    }
    c.rmdir(path)
}

pub fn rm(name: &str, def: &Value, path: &str, dir: bool) -> Result<(), String> {
    with(name, def, |c| rm_all(c, path, dir))
}

pub fn chmod(name: &str, def: &Value, path: &str, mode: u32) -> Result<(), String> {
    with(name, def, |c| c.site(format!("CHMOD {mode:o} {path}")).map(|_| ()))
}

pub fn mv(name: &str, def: &Value, from: &str, to: &str) -> Result<(), String> {
    with(name, def, |c| c.rename(from, to))
}

pub fn cat(name: &str, def: &Value, path: &str, limit: u64) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    with(name, def, |c| {
        out.clear();
        let s = c.retr_as_stream(path)?;
        let mut taken = s.take(limit);
        taken.read_to_end(&mut out).map_err(FtpError::ConnectionError)?;
        // stopping early leaves the data connection open: the stream is dropped, the server told to give up
        let _ = c.abort(taken.into_inner());
        Ok(())
    })?;
    Ok(out)
}

fn tree_size_remote(c: &mut FtpStream, path: &str, dir: bool) -> u64 {
    if !dir {
        return c.size(path).unwrap_or(0) as u64;
    }
    let Ok(lines) = c.list(Some(path)) else { return 0 };
    lines
        .iter()
        .filter_map(|l| Listed::try_from(l.as_str()).ok())
        .filter(|f| f.name() != "." && f.name() != "..")
        .map(|f| if f.is_directory() { tree_size_remote(c, &format!("{}/{}", path.trim_end_matches('/'), f.name()), true) } else { f.size() as u64 })
        .sum()
}

fn get_tree(c: &mut FtpStream, src: &str, dir: bool, dst: &Path, done: &mut u64, total: u64, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
    if dir {
        std::fs::create_dir_all(dst).map_err(|e| e.to_string())?;
        let lines = c.list(Some(src)).map_err(|e| e.to_string())?;
        for l in lines {
            let Ok(f) = Listed::try_from(l.as_str()) else { continue };
            if f.name() == "." || f.name() == ".." {
                continue;
            }
            get_tree(c, &format!("{}/{}", src.trim_end_matches('/'), f.name()), f.is_directory(), &dst.join(f.name()), done, total, progress)?;
        }
        return Ok(());
    }
    if let Some(p) = dst.parent() {
        std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    let mut s = c.retr_as_stream(src).map_err(|e| e.to_string())?;
    let mut w = std::fs::File::create(dst).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = s.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        w.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        *done += n as u64;
        progress(*done, total);
    }
    c.finalize_retr_stream(s).map_err(|e| e.to_string())
}

fn put_tree(c: &mut FtpStream, src: &Path, dst: &str, done: &mut u64, total: u64, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
    let md = std::fs::metadata(src).map_err(|e| format!("{}: {e}", src.display()))?;
    if md.is_dir() {
        let _ = c.mkdir(dst);
        for e in std::fs::read_dir(src).map_err(|e| e.to_string())?.flatten() {
            put_tree(c, &e.path(), &format!("{}/{}", dst.trim_end_matches('/'), e.file_name().to_string_lossy()), done, total, progress)?;
        }
        return Ok(());
    }
    let mut r = std::fs::File::open(src).map_err(|e| e.to_string())?;
    let n = c.put_file(dst, &mut r).map_err(|e| e.to_string())?;
    *done += n;
    progress(*done, total);
    Ok(())
}

fn local_size(p: &Path) -> u64 {
    match std::fs::metadata(p) {
        Ok(m) if m.is_dir() => std::fs::read_dir(p).map(|rd| rd.flatten().map(|e| local_size(&e.path())).sum()).unwrap_or(0),
        Ok(m) => m.len(),
        Err(_) => 0,
    }
}

/// Copy a file or a tree from the remote (`get`) or to it.
pub fn transfer(name: &str, def: &Value, get: bool, path: &str, local: &Path, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
    let c = conn(name, def)?;
    let mut g = c.lock().map_err(|e| e.to_string())?;
    let mut done = 0;
    if get {
        let dir = path.trim_end_matches('/').is_empty() || {
            let trimmed = path.trim_end_matches('/');
            let (parent, base) = trimmed.rsplit_once('/').map(|(p, b)| (if p.is_empty() { "/" } else { p }, b)).unwrap_or(("", trimmed));
            g.list(dir_arg(parent)).ok().map(|l| parse(&l)).and_then(|v| v.into_iter().find(|e| e.name == base)).map(|e| e.dir).unwrap_or(false)
        };
        let total = tree_size_remote(&mut g, path, dir);
        get_tree(&mut g, path, dir, local, &mut done, total, progress)
    } else {
        put_tree(&mut g, local, path, &mut done, local_size(local), progress)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listing_is_read_as_unix_or_dos_lines() {
        let e = parse(&[
            "drwxr-xr-x   2 ftp ftp        4096 Nov 22 10:00 docs".to_string(),
            "-rw-r--r--   1 ftp ftp          12 Nov 22 10:01 a.txt".to_string(),
            "drwxr-xr-x   2 ftp ftp        4096 Nov 22 10:00 .".to_string(),
            "garbage".to_string(),
        ]);
        assert_eq!(e.len(), 2);
        assert_eq!((e[0].name.as_str(), e[0].dir), ("docs", true));
        assert_eq!((e[1].name.as_str(), e[1].dir, e[1].size), ("a.txt", false, 12));
    }

    #[test]
    fn a_server_that_is_not_there_is_an_error_not_a_hang() {
        let e = connect("t", &serde_json::json!({"host": "127.0.0.1", "port": 1, "connect_timeout": 2})).err().unwrap();
        assert!(e.contains("127.0.0.1"), "{e}");
    }
}
