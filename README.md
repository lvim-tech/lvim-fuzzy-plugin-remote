# lvim-fuzzy-plugin-remote

The **remote** plugin of the lvim fuzzy tools (`lvim-fuzzy-commander`, `lvim-fuzzy-cli`, the Neovim picker
`lvim-fuzzy-picker`, and `lvim-files`). It makes the files of **another machine, a cloud or a mount** look like
directories: it lists, makes, moves, removes and transfers them. The tool that asked draws them. WHICH ENGINE serves a
remote is the plugin's configuration, so one setup serves every tool — and each tool may override it for itself.

It is a `process` plugin (JSON lines) of the `lvim-fuzzy-plugin` host and ships **inside** `lvim-fuzzy-cli` and
`lvim-fuzzy-commander`: a tool writes `~/.config/lvim-plugins/lvim-fuzzy-plugin-remote/plugin.toml` only when its config says so — `[plugins.lvim-fuzzy-plugin-remote] install = "bundled"` (or the path of a program that answers as the plugin). The prompt for an SSH key's passphrase is the plugin host's (`lvim_fuzzy_plugin::askpass`, shared with the git plugin).


## Installation

A plugin is a program of its own — no tool carries it. `./scripts/install.sh` builds it (`cargo build --release`), puts the program in
`~/.local/bin/` and writes its `plugin.toml` (with `exec` pointing at that program) into the shared plugins directory
`~/.config/lvim-plugins/lvim-fuzzy-plugin-remote/`; lvc, lfz and the Neovim picker find it there. The old `install = "bundled"` lines of a tool's
config are gone (a tool refuses to start with one).

## Where it is used

| App | What for |
|---|---|
| **lvc** | the panels on a server, a cloud or a mount: browsing, copy / move / delete / permissions, the connections list and its form (`r` group) |
| lfz, the Neovim picker | not used (the plugin is not loaded there) |

## Its buttons

`plugin.toml` places the group `r` (connections, new, change, delete): each an `[actions.*]` with `builtin = "remote-…"`, the operation lvc does.
Move them in lvc's config (`[plugins.lvim-fuzzy-plugin-remote.keys] connections = "r k"`); a key somebody has is an error and lvc does not start.

## Engines

| engine | what | serves |
|---|---|---|
| `rclone` | the program `rclone` (`lsjson`, `copyto`, `moveto`, `deletefile`, `purge`, `mkdir`, `cat`) | everything rclone knows: SFTP, FTP, S3, Google Drive, Dropbox, OneDrive, WebDAV, SMB … — its remotes are made with `rclone config` |
| `sftp` | SFTP over SSH with libssh2: `~/.ssh/config` understood (`ssh -G`), the ssh-agent, then key files, then a password; the host key must be in `known_hosts`; permissions, owners and symbolic links come through | SSH servers (not behind a `ProxyJump`: use `mount` or `rclone` there) |
| `ftp` | plain FTP (`suppaftp`) | FTP servers (FTPS: use `rclone`) |
| `mount` | a directory the remote is mounted on (`sshfs`, `rclone mount`, `gio mount` …): a `mount` command, or a `root` that is mounted already | whatever mounts; the files are ordinary files, with their permissions and owners |
| yours | `kind = "command"`: shell command lines with `{remote} {path} {to} {local} {limit}` | anything |

```toml
[remotes.work]                    # a server over SSH, mounted when first used
engine = "mount"
mount  = "sshfs me@work.example.org: {mnt}"

[engines.adb]                     # an engine of your own
kind = "command"
list = "adb-ls {path}"            # prints an rclone-lsjson list
get  = "adb pull {path} {local}"
```

A call that gets no answer in `timeout` seconds (a dead mount, a stalled network) is reported as that, and the tool
stays alive.

## The calls

`remotes`, `list`, `stat`, `mkdir`, `rm`, `mv`, `cat`, `chmod`, `chown`, `symlink`, `users` (the REMOTE machine's users and groups, from its `/etc/passwd` and `/etc/group`), `walk` (every path under a directory, for a finder) — JSON in, one instruction out (see `src/lib.rs`). A call may carry a `site` (a connection's entry made on the spot). Connections made in a tool are written into the shared settings file by `sites::save` (comments in the file stay; a password never). Transfers of
whole files and trees — and `rm`, `mkdir`, `touch`, `mv`, `chmod`, `chown`, `symlink` as one job — are the stand-alone `lvim-fuzzy-plugin-remote xfer get|put REMOTE PATH LOCAL` (settings as JSON in
`LVIM_FUZZY_REMOTE_CONFIG`): progress as JSON lines, `{"ok":true}` or `{"error":"…"}` at the end, stopped by a signal.

## License

BSD-3-Clause.
