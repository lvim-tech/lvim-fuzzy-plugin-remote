//! The connections (sites) made in the tools: `[remotes.<name>]` tables of the plugin's SHARED settings file,
//! `<plugins root>/lvim-fuzzy-plugin-remote.toml` — the layer every tool reads, so a connection made in lvc is there in lfz too.
//! The file is edited in place (the comments and the order of what is there stay). A password is never written.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use toml_edit::{DocumentMut, Item, Table, value};

/// The keys a site may have, and what each is for (the tools build their forms from this list).
pub const FIELDS: [(&str, &str); 13] = [
    ("engine", "sftp, ftp, rclone, mount"),
    ("host", "a host name, or a name ~/.ssh/config knows (sftp, ftp)"),
    ("port", "the port (sftp 22, ftp 21)"),
    ("user", "the user name"),
    ("key", "an identity file (sftp; the ssh-agent is tried first)"),
    ("path", "where to start in the remote (sftp: ~ is the home)"),
    ("remote", "rclone: a remote of `rclone config`, or a connection string like :sftp,host=h,user=u:"),
    ("via", "mount: sshfs (an SSH server) or rclone (an rclone remote), the command is made from the other fields"),
    ("folder", "mount: the folder on the server to open (sshfs / rclone); empty: the top"),
    ("mount", "mount: the command that mounts it, {mnt} = where"),
    ("root", "mount: a directory it is mounted on already"),
    ("strict_host_key", "sftp: false accepts a host key that is not in known_hosts"),
    ("connect_timeout", "seconds to wait for the connection"),
];

/// The `Host` names of `~/.ssh/config` (no wildcards): what a form can offer as the server to connect to.
pub fn ssh_hosts() -> Vec<String> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let text = std::fs::read_to_string(home.join(".ssh/config")).unwrap_or_default();
    let mut v: Vec<String> = Vec::new();
    for l in text.lines() {
        let l = l.trim();
        let Some(rest) = l.strip_prefix("Host ").or_else(|| l.strip_prefix("host ")).or_else(|| l.strip_prefix("Host\t")) else { continue };
        for h in rest.split_whitespace() {
            if !h.contains(['*', '?', '!']) && !v.iter().any(|x| x == h) {
                v.push(h.to_string());
            }
        }
    }
    v
}

/// The private keys a form can offer: every file of `~/.ssh` that holds one (whatever its name: `id_ed25519`, `jethosting`, `work.pem`)
/// and every `IdentityFile` of `~/.ssh/config`, as `~/…` paths.
pub fn ssh_keys() -> Vec<String> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    keys_in(&home, &std::fs::read_to_string(home.join(".ssh/config")).unwrap_or_default())
}

/// [`ssh_keys`] for a home directory and the text of its `.ssh/config`.
pub fn keys_in(home: &Path, config: &str) -> Vec<String> {
    let shown = |p: &Path| match p.strip_prefix(home) {
        Ok(r) => format!("~/{}", r.display()),
        Err(_) => p.display().to_string(),
    };
    let mut v: Vec<String> = Vec::new();
    let push = |p: &Path, v: &mut Vec<String>| {
        let s = shown(p);
        if !v.contains(&s) {
            v.push(s);
        }
    };
    if let Ok(rd) = std::fs::read_dir(home.join(".ssh")) {
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            // a private key is a small text file that says so in its first lines
            if !p.is_file() || name.ends_with(".pub") || name.starts_with("known_hosts") || name.starts_with("authorized_keys") || name == "config" {
                continue;
            }
            let mut buf = [0u8; 256];
            let n = std::fs::File::open(&p).and_then(|mut f| std::io::Read::read(&mut f, &mut buf)).unwrap_or(0);
            if String::from_utf8_lossy(&buf[..n]).contains("PRIVATE KEY") {
                push(&p, &mut v);
            }
        }
    }
    for l in config.lines() {
        let l = l.trim();
        let Some(rest) = l.strip_prefix("IdentityFile ").or_else(|| l.strip_prefix("identityfile ")) else { continue };
        let rest = rest.trim().trim_matches('"');
        let p = match rest.strip_prefix("~/") {
            Some(r) => home.join(r),
            None => PathBuf::from(rest),
        };
        if p.is_file() {
            push(&p, &mut v);
        }
    }
    v.sort();
    v
}

/// The file the connections are in.
pub fn file(root: &Path) -> PathBuf {
    root.join("lvim-fuzzy-plugin-remote.toml")
}

fn read(root: &Path) -> Result<DocumentMut, String> {
    let text = std::fs::read_to_string(file(root)).unwrap_or_default();
    text.parse::<DocumentMut>().map_err(|e| format!("{}: {e}", file(root).display()))
}

fn write(root: &Path, doc: &DocumentMut) -> Result<(), String> {
    std::fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
    let tmp = file(root).with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, doc.to_string()).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, file(root)).map_err(|e| e.to_string())
}

/// A name that is safe as a table key and in a path: letters, digits, `-`, `_`, `.`, `@`.
pub fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.chars().all(|c| c.is_alphanumeric() || "-_.@".contains(c))
}

/// Write (or replace) the site `name` with `fields` (strings, numbers, booleans; an empty string leaves the key out).
pub fn save(root: &Path, name: &str, fields: &Map<String, Value>) -> Result<(), String> {
    if !valid_name(name) {
        return Err(format!("`{name}` is not a name (letters, digits, - _ . @)"));
    }
    let mut doc = read(root)?;
    let remotes = doc.entry("remotes").or_insert(Item::Table(Table::new()));
    let Some(remotes) = remotes.as_table_mut() else { return Err("`remotes` in the file is not a table".into()) };
    remotes.set_implicit(true);
    let mut t = Table::new();
    for (k, v) in fields {
        match v {
            Value::String(s) if !s.is_empty() => {
                t.insert(k, value(s.as_str()));
            }
            Value::Number(n) if n.is_i64() => {
                t.insert(k, value(n.as_i64().unwrap_or(0)));
            }
            Value::Bool(b) => {
                t.insert(k, value(*b));
            }
            _ => {}
        }
    }
    remotes.insert(name, Item::Table(t));
    write(root, &doc)
}

/// Remove the site `name`. Ok(false): there was no such site in the file.
pub fn delete(root: &Path, name: &str) -> Result<bool, String> {
    let mut doc = read(root)?;
    let Some(remotes) = doc.get_mut("remotes").and_then(Item::as_table_mut) else { return Ok(false) };
    let had = remotes.remove(name).is_some();
    if had {
        write(root, &doc)?;
    }
    Ok(had)
}

/// The names of the sites in the file, in the order they are written.
pub fn names(root: &Path) -> Vec<String> {
    let Ok(doc) = read(root) else { return Vec::new() };
    doc.get("remotes").and_then(Item::as_table).map(|t| t.iter().map(|(k, _)| k.to_string()).collect()).unwrap_or_default()
}

/// The site `name` as written in the file (None: not there).
pub fn load(root: &Path, name: &str) -> Option<Map<String, Value>> {
    let doc = read(root).ok()?;
    let t = doc.get("remotes")?.get(name)?.as_table()?;
    let mut m = Map::new();
    for (k, v) in t.iter() {
        if let Some(s) = v.as_str() {
            m.insert(k.to_string(), Value::String(s.to_string()));
        } else if let Some(i) = v.as_integer() {
            m.insert(k.to_string(), Value::from(i));
        } else if let Some(b) = v.as_bool() {
            m.insert(k.to_string(), Value::Bool(b));
        }
    }
    Some(m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lvim-remote-sites-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn fields(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn a_site_is_saved_changed_and_deleted_and_the_comments_stay() {
        let d = tmp("save");
        std::fs::write(file(&d), "# my own note\ntimeout = 5\n\n[remotes.old]\nengine = \"ftp\" # keep\nhost = \"h\"\n").unwrap();
        save(&d, "work", &fields(json!({"engine": "sftp", "host": "work.example.org", "port": 2222, "user": "me", "key": "", "strict_host_key": false}))).unwrap();
        let text = std::fs::read_to_string(file(&d)).unwrap();
        assert!(text.contains("# my own note") && text.contains("# keep") && text.contains("timeout = 5"), "{text}");
        let w = load(&d, "work").unwrap();
        assert_eq!((w["engine"].as_str(), w["port"].as_i64(), w["user"].as_str()), (Some("sftp"), Some(2222), Some("me")));
        // an empty value leaves the key out; the strict flag is kept as a boolean
        assert!(!w.contains_key("key"));
        assert_eq!(w["strict_host_key"], json!(false));
        // changing it replaces the table
        save(&d, "work", &fields(json!({"engine": "sftp", "host": "other"}))).unwrap();
        assert_eq!(load(&d, "work").unwrap()["host"], "other");
        assert!(!load(&d, "work").unwrap().contains_key("user"));
        // deleting leaves the others
        assert!(delete(&d, "work").unwrap());
        assert!(!delete(&d, "work").unwrap());
        assert!(load(&d, "old").is_some() && load(&d, "work").is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_keys_are_found_by_what_is_in_them_not_by_their_name() {
        let d = tmp("keys");
        let ssh = d.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(ssh.join("jethosting"), "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n").unwrap();
        std::fs::write(ssh.join("jethosting.pub"), "ssh-ed25519 AAAA me\n").unwrap();
        std::fs::write(ssh.join("known_hosts"), "h ssh-ed25519 AAAA\n").unwrap();
        std::fs::write(ssh.join("work.pem"), "-----BEGIN RSA PRIVATE KEY-----\n").unwrap();
        std::fs::write(ssh.join("notes.txt"), "not a key\n").unwrap();
        std::fs::create_dir_all(d.join("elsewhere")).unwrap();
        std::fs::write(d.join("elsewhere/special"), "x").unwrap();
        let keys = keys_in(&d, "Host a\n  IdentityFile ~/elsewhere/special\n  IdentityFile ~/missing\n");
        assert_eq!(keys, vec!["~/.ssh/jethosting", "~/.ssh/work.pem", "~/elsewhere/special"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_bad_name_or_file_is_an_error() {
        let d = tmp("bad");
        assert!(save(&d, "a b", &Map::new()).is_err());
        assert!(save(&d, "", &Map::new()).is_err());
        std::fs::write(file(&d), "not [ toml").unwrap();
        assert!(save(&d, "x", &Map::new()).unwrap_err().contains("lvim-fuzzy-plugin-remote.toml"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn no_file_means_no_sites() {
        let d = tmp("none");
        assert!(load(&d, "x").is_none());
        assert!(!delete(&d, "x").unwrap());
        save(&d, "first", &fields(json!({"engine": "ftp", "host": "h"}))).unwrap();
        assert!(load(&d, "first").is_some());
        let _ = std::fs::remove_dir_all(&d);
    }
}
