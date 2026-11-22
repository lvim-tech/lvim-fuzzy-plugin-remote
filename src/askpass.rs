//! The passphrase of a private key, asked for with what is on the machine: the passphrase prompt the user already has. Tried
//! in this order:
//!
//! 1. the site's own `askpass` — a command that prints the passphrase (`{prompt}` is the question, quoted);
//! 2. the site's own `pinentry` — a pinentry program (it speaks the Assuan protocol: `ward`, `pinentry-qt`, …);
//! 3. the `pinentry-program` of `~/.gnupg/gpg-agent.conf` (where `ward install` puts `ward`);
//! 4. `pinentry` on the PATH;
//! 5. `$SSH_ASKPASS`.
//!
//! The passphrase is then given to the ssh-agent (`ssh-add`, which asks for it through a one-line script of ours that exists for
//! that moment), so every later connection — the plugin's and the transfer jobs' — is let in by the agent and nobody is asked
//! twice. Without an agent it is kept in this process only.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

/// Passphrases of this process, by key file (used when there is no agent).
fn kept() -> &'static Mutex<HashMap<String, String>> {
    static K: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    K.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn remembered(key: &str) -> Option<String> {
    kept().lock().ok()?.get(key).cloned()
}

pub fn remember(key: &str, passphrase: &str) {
    if let Ok(mut m) = kept().lock() {
        m.insert(key.to_string(), passphrase.to_string());
    }
}

/// `%`, CR and LF are percent-escaped in an Assuan line.
pub fn assuan_escape(s: &str) -> String {
    s.replace('%', "%25").replace('\r', "%0D").replace('\n', "%0A")
}

pub fn assuan_unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The `pinentry-program` line of `~/.gnupg/gpg-agent.conf`.
fn pinentry_of_gpg_agent() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let text = std::fs::read_to_string(home.join(".gnupg/gpg-agent.conf")).ok()?;
    text.lines().find_map(|l| l.trim().strip_prefix("pinentry-program").map(|r| PathBuf::from(r.trim())))
}

/// Ask a pinentry program for a passphrase: `description` is what it says, the answer is the text.
pub fn pinentry_get(program: &Path, title: &str, description: &str) -> Result<String, String> {
    let mut child = Command::new(program)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{}: {e}", program.display()))?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let mut out = BufReader::new(child.stdout.take().ok_or("no stdout")?);
    let mut line = String::new();
    let read = |out: &mut BufReader<_>, line: &mut String| -> Result<String, String> {
        line.clear();
        out.read_line(line).map_err(|e| e.to_string())?;
        Ok(line.trim_end().to_string())
    };
    // the greeting
    let hello = read(&mut out, &mut line)?;
    if !hello.starts_with("OK") {
        return Err(format!("{}: {hello}", program.display()));
    }
    for cmd in [format!("SETTITLE {}", assuan_escape(title)), format!("SETDESC {}", assuan_escape(description)), "SETPROMPT Passphrase:".to_string()] {
        writeln!(stdin, "{cmd}").map_err(|e| e.to_string())?;
        let r = read(&mut out, &mut line)?;
        if !r.starts_with("OK") {
            return Err(format!("{}: {r}", program.display()));
        }
    }
    writeln!(stdin, "GETPIN").map_err(|e| e.to_string())?;
    let mut secret: Option<String> = None;
    loop {
        let r = read(&mut out, &mut line)?;
        if let Some(d) = r.strip_prefix("D ") {
            secret = Some(assuan_unescape(d));
        } else if r.starts_with("OK") {
            break;
        } else if r.starts_with("ERR") {
            let _ = writeln!(stdin, "BYE");
            let _ = child.wait();
            // 83886179: the user cancelled
            return Err(if r.contains("83886179") || r.to_lowercase().contains("cancel") { "cancelled".to_string() } else { r });
        } else if r.is_empty() {
            return Err("the prompt closed without an answer".into());
        }
    }
    let _ = writeln!(stdin, "BYE");
    let _ = child.wait();
    secret.ok_or_else(|| "no passphrase was given".to_string())
}

/// A command that prints the passphrase (the site's `askpass`, or `$SSH_ASKPASS` with the question as its argument).
fn command_get(cmd: &str, prompt: &str) -> Result<String, String> {
    let line = if cmd.contains("{prompt}") { cmd.replace("{prompt}", &crate::engine::quote(prompt)) } else { format!("{cmd} {}", crate::engine::quote(prompt)) };
    let o = Command::new("sh").arg("-c").arg(&line).stdin(Stdio::null()).stderr(Stdio::null()).output().map_err(|e| e.to_string())?;
    if !o.status.success() {
        return Err("cancelled".into());
    }
    let t = String::from_utf8_lossy(&o.stdout).trim_end_matches(['\n', '\r']).to_string();
    if t.is_empty() { Err("no passphrase was given".into()) } else { Ok(t) }
}

/// The passphrase of `key`, from the first prompt there is (see the top of this file).
pub fn passphrase(def: &Value, key: &str) -> Result<String, String> {
    if let Some(p) = remembered(key) {
        return Ok(p);
    }
    let description = format!("Enter the passphrase of the SSH key {key}");
    if let Some(c) = def["askpass"].as_str().filter(|c| !c.is_empty()) {
        return command_get(c, &description);
    }
    let candidates: Vec<PathBuf> = def["pinentry"]
        .as_str()
        .map(PathBuf::from)
        .into_iter()
        .chain(pinentry_of_gpg_agent())
        .chain(which("pinentry"))
        .filter(|p| p.is_file())
        .collect();
    let mut last = String::new();
    for p in &candidates {
        match pinentry_get(p, "lvim — SSH key", &description) {
            Ok(s) => return Ok(s),
            // the user said no: that is the answer
            Err(e) if e == "cancelled" => return Err(e),
            Err(e) => last = e,
        }
    }
    if let Ok(c) = std::env::var("SSH_ASKPASS")
        && !c.is_empty()
    {
        return command_get(&c, &description);
    }
    Err(if last.is_empty() { "no passphrase prompt on this machine (a pinentry, or SSH_ASKPASS): set `askpass` or `pinentry` in the connection".into() } else { last })
}

fn which(prog: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join(prog)).find(|f| f.is_file()))
}

/// Give the unlocked key to the ssh-agent: `ssh-add` asks for the passphrase through a script that prints it (its environment
/// has it, the file has not). Returns whether the agent has the key now.
pub fn add_to_agent(key: &str, passphrase: &str) -> bool {
    if std::env::var_os("SSH_AUTH_SOCK").is_none() || which("ssh-add").is_none() {
        return false;
    }
    let dir = crate::engine::cache_dir();
    let _ = std::fs::create_dir_all(&dir);
    let script = dir.join(format!("askpass-{}.sh", std::process::id()));
    if std::fs::write(&script, "#!/bin/sh\nprintf '%s\\n' \"$LVIM_REMOTE_PASSPHRASE\"\n").is_err() {
        return false;
    }
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700));
    let path = match key.strip_prefix("~/") {
        Some(r) => PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(r),
        None => PathBuf::from(key),
    };
    let ok = Command::new("ssh-add")
        .arg(&path)
        .env("SSH_ASKPASS", &script)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env("LVIM_REMOTE_PASSPHRASE", passphrase)
        .env("DISPLAY", std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let _ = std::fs::remove_file(&script);
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assuan_lines_are_escaped_and_read_back() {
        assert_eq!(assuan_escape("a%b\nc"), "a%25b%0Ac");
        assert_eq!(assuan_unescape("a%25b%0Ac"), "a%b\nc");
        assert_eq!(assuan_unescape("plain"), "plain");
        // a lone % is left as it is
        assert_eq!(assuan_unescape("50%"), "50%");
        assert_eq!(assuan_unescape("%zz"), "%zz");
    }

    fn fake(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lvim-remote-askpass-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_pinentry_is_asked_in_assuan() {
        let d = tmp("pin");
        // answers what a pinentry answers: OK to the settings, the secret (with an escaped %) to GETPIN
        let p = fake(&d, "pinentry-fake", "echo 'OK Pleased to meet you'\nwhile read -r l; do case \"$l\" in GETPIN) echo 'D s3cr%25t'; echo OK;; BYE) echo OK; exit 0;; *) echo OK;; esac; done\n");
        assert_eq!(pinentry_get(&p, "t", "d").unwrap(), "s3cr%t");
        // the user said no
        let n = fake(&d, "pinentry-no", "echo 'OK hi'\nwhile read -r l; do case \"$l\" in GETPIN) echo 'ERR 83886179 Operation cancelled';; BYE) echo OK; exit 0;; *) echo OK;; esac; done\n");
        assert_eq!(pinentry_get(&n, "t", "d").unwrap_err(), "cancelled");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_sites_own_askpass_and_pinentry_come_first_and_the_answer_is_kept() {
        let d = tmp("order");
        let pin = fake(&d, "pe", "echo 'OK hi'\nwhile read -r l; do case \"$l\" in GETPIN) echo 'D from-pinentry'; echo OK;; BYE) echo OK; exit 0;; *) echo OK;; esac; done\n");
        let key = format!("{}/k1", d.display());
        let got = passphrase(&serde_json::json!({"askpass": "printf 'from-askpass\\n' #"}), &key).unwrap();
        assert_eq!(got, "from-askpass");
        // the passphrase is kept for this process once it is asked for and remembered
        remember(&key, &got);
        assert_eq!(passphrase(&serde_json::json!({}), &key).unwrap(), "from-askpass");
        let key2 = format!("{}/k2", d.display());
        assert_eq!(passphrase(&serde_json::json!({"pinentry": pin}), &key2).unwrap(), "from-pinentry");
        let _ = std::fs::remove_dir_all(&d);
    }
}
