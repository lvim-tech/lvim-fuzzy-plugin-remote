//! The passphrase of a private key, asked for with what is on the machine (the prompt code is the plugin host's: `lvim_fuzzy_plugin::askpass`,
//! tried in the order described there), then given to the ssh-agent (`ssh-add`, which asks for it through a one-line script of ours that
//! exists for that moment), so every later connection — the plugin's and the transfer jobs' — is let in by the agent and nobody is asked twice.
//! Without an agent it is kept in this process only.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

use lvim_fuzzy_plugin::askpass::which;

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

/// The passphrase of `key`, from the first prompt there is.
pub fn passphrase(def: &Value, key: &str) -> Result<String, String> {
    if let Some(p) = remembered(key) {
        return Ok(p);
    }
    // a person is waited for: the calls in flight do not time out meanwhile
    let _w = crate::waiting();
    lvim_fuzzy_plugin::askpass::ask(def, "lvim — SSH key", &format!("Enter the passphrase of the SSH key {key}"))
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
    let used = dir.join(format!("askpass-{}.used", std::process::id()));
    let _ = std::fs::remove_file(&used);
    // the passphrase is given ONCE: ssh-add asks again and again after a wrong one (it never ends by itself), so the second ask fails
    let body = format!("#!/bin/sh\nif [ -e '{u}' ]; then exit 1; fi\n: > '{u}'\nprintf '%s\\n' \"$LVIM_REMOTE_PASSPHRASE\"\n", u = used.display());
    // a NEW file, private from the start (never through a link left at that name)
    let _ = std::fs::remove_file(&script);
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let made = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o700).open(&script).and_then(|mut f| f.write_all(body.as_bytes()));
        if made.is_err() {
            return false;
        }
    }
    let path = match key.strip_prefix("~/") {
        Some(r) => PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(r),
        None => PathBuf::from(key),
    };
    let child = Command::new("ssh-add")
        .arg(&path)
        .env("SSH_ASKPASS", &script)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env("LVIM_REMOTE_PASSPHRASE", passphrase)
        .env("DISPLAY", std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let ok = match child {
        Ok(mut c) => {
            // no more than a little: a wrong passphrase must not leave it running
            let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
            loop {
                match c.try_wait() {
                    Ok(Some(st)) => break st.success(),
                    Ok(None) if std::time::Instant::now() < until => std::thread::sleep(std::time::Duration::from_millis(50)),
                    _ => {
                        let _ = c.kill();
                        let _ = c.wait();
                        break false;
                    }
                }
            }
        }
        Err(_) => false,
    };
    let _ = std::fs::remove_file(&script);
    let _ = std::fs::remove_file(&used);
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_passphrase_that_was_asked_for_is_kept_for_this_process() {
        let d = lvim_fuzzy_plugin::testutil::TempDir::new("lvim-remote-askpass-keep", "t");
        let key = format!("{}/k1", d.display());
        let got = passphrase(&serde_json::json!({"askpass": "printf 'from-askpass\\n' #"}), &key).unwrap();
        assert_eq!(got, "from-askpass");
        remember(&key, &got);
        assert_eq!(passphrase(&serde_json::json!({}), &key).unwrap(), "from-askpass");
    }
}
