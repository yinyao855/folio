use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use gpui::App;

use crate::config::{config_dir, config_file};
use crate::fs_listing::sort_default;
use crate::model::Entry;

// ----- SFTP servers (browse remote hosts over SSH) ---------------------------

/// A saved SFTP server. Auth is delegated to the system `ssh`/`sftp`, so a
/// server is mostly a host reference; `key` is only used in "configure in-app"
/// mode (otherwise the user's `~/.ssh` config/keys/agent handle auth).
#[derive(Clone, Default, PartialEq)]
pub(crate) struct SftpServer {
    /// Display label in the sidebar.
    pub(crate) name: String,
    /// Hostname or a `~/.ssh/config` alias.
    pub(crate) host: String,
    /// Login user (empty = from ssh config / current user).
    pub(crate) user: String,
    /// Port (0 = default / from ssh config).
    pub(crate) port: u16,
    /// Explicit private-key path (in-app auth mode only; empty otherwise).
    pub(crate) key: String,
    /// True when this server authenticates with a password (stored in the macOS
    /// Keychain, fetched at connect time via an askpass helper). False = use the
    /// user's ~/.ssh keys/agent (or the explicit `key`).
    pub(crate) use_password: bool,
    /// Reconnect and reopen this server automatically on launch.
    pub(crate) auto_reopen: bool,
}

impl SftpServer {
    /// The `[user@]host` target passed to ssh/sftp.
    fn target(&self) -> String {
        if self.user.trim().is_empty() {
            self.host.trim().to_string()
        } else {
            format!("{}@{}", self.user.trim(), self.host.trim())
        }
    }

    /// A short display of the connection ("user@host:port").
    pub(crate) fn display(&self) -> String {
        let mut s = self.target();
        if self.port != 0 {
            s.push_str(&format!(":{}", self.port));
        }
        s
    }
}

/// Which tab of the Connect-to-Server dialog is showing.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ServerMode {
    /// A single address (smb://, afp://, ftp://, or sftp://[user@]host).
    Quick,
    /// SFTP with an explicit username + password (stored in the Keychain).
    Credentials,
}

/// A focused field in the Credentials tab.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum CredField {
    Name,
    Host,
    User,
    Port,
    Password,
}

/// State of the Connect-to-Server dialog.
#[derive(Clone)]
pub(crate) struct ServerForm {
    pub(crate) mode: ServerMode,
    /// Quick tab: the address being typed.
    pub(crate) addr: String,
    /// Credentials tab fields.
    pub(crate) name: String,
    pub(crate) host: String,
    pub(crate) user: String,
    pub(crate) port: String,
    pub(crate) password: String,
    pub(crate) field: CredField,
    /// "Reconnect on launch" toggle for the server being added.
    pub(crate) auto_reopen: bool,
    /// When editing an existing server, its original `display()` (so submit
    /// replaces it instead of adding a duplicate). `None` = adding a new one.
    pub(crate) editing: Option<String>,
}

impl Default for ServerForm {
    fn default() -> Self {
        ServerForm {
            mode: ServerMode::Quick,
            addr: String::new(),
            name: String::new(),
            host: String::new(),
            user: String::new(),
            port: String::new(),
            password: String::new(),
            field: CredField::Host,
            auto_reopen: false,
            editing: None,
        }
    }
}

impl ServerForm {
    /// Pre-fill the dialog from an existing server, for editing. Password
    /// servers open the Credentials tab; key/agent servers open Quick.
    pub(crate) fn editing_server(s: &SftpServer) -> Self {
        if s.use_password {
            ServerForm {
                mode: ServerMode::Credentials,
                name: s.name.clone(),
                host: s.host.clone(),
                user: s.user.clone(),
                port: if s.port == 0 { String::new() } else { s.port.to_string() },
                auto_reopen: s.auto_reopen,
                editing: Some(s.display()),
                field: CredField::Host,
                ..ServerForm::default()
            }
        } else {
            ServerForm {
                mode: ServerMode::Quick,
                addr: format!("sftp://{}", s.display()),
                auto_reopen: s.auto_reopen,
                editing: Some(s.display()),
                ..ServerForm::default()
            }
        }
    }
}

impl ServerForm {
    /// The credentials field currently focused, as a mutable string.
    fn field_mut(&mut self) -> &mut String {
        match self.field {
            CredField::Name => &mut self.name,
            CredField::Host => &mut self.host,
            CredField::User => &mut self.user,
            CredField::Port => &mut self.port,
            CredField::Password => &mut self.password,
        }
    }

    /// The string being edited: the Quick address, or the focused credentials
    /// field.
    pub(crate) fn active_field(&mut self) -> &mut String {
        match self.mode {
            ServerMode::Quick => &mut self.addr,
            ServerMode::Credentials => self.field_mut(),
        }
    }

    /// Advance focus to the next credentials field (Tab).
    pub(crate) fn next_field(&mut self) {
        self.field = match self.field {
            CredField::Name => CredField::Host,
            CredField::Host => CredField::User,
            CredField::User => CredField::Port,
            CredField::Port => CredField::Password,
            CredField::Password => CredField::Name,
        };
    }
}

/// The Keychain account name for a server's password.
fn keychain_account(s: &SftpServer) -> String {
    format!("sftp:{}", s.display())
}

/// Store a server's password in the login Keychain (updating any existing one).
pub(crate) fn keychain_set_password(s: &SftpServer, pw: &str) {
    let _ = Command::new("security")
        .args(["add-generic-password", "-U", "-s", "folio-sftp", "-a"])
        .arg(keychain_account(s))
        .arg("-w")
        .arg(pw)
        .output();
}

/// Remove a server's stored password.
pub(crate) fn keychain_delete_password(s: &SftpServer) {
    let _ = Command::new("security")
        .args(["delete-generic-password", "-s", "folio-sftp", "-a"])
        .arg(keychain_account(s))
        .output();
}

/// Read a server's stored password back from the Keychain (empty = none).
fn keychain_get_password(s: &SftpServer) -> Option<String> {
    let out = Command::new("security")
        .args(["find-generic-password", "-w", "-s", "folio-sftp", "-a"])
        .arg(keychain_account(s))
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let pw = String::from_utf8_lossy(&out.stdout);
    let pw = pw.trim_end_matches(['\n', '\r']);
    (!pw.is_empty()).then(|| pw.to_string())
}

/// The `expect` script that establishes a password SSH connection: it drives
/// `sftp`, types the password at the prompt (password AND keyboard-interactive
/// servers both use this prompt), and leaves a persistent ControlMaster socket
/// that later operations reuse without re-authenticating. Created once.
/// Args: <control-socket> <user@host> <port>. Env: FOLIO_SFTP_PW.
fn ensure_connect_expect() -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = config_dir()?.join("sftp-connect.exp");
    let body = r#"#!/usr/bin/expect -f
set timeout 25
set sock [lindex $argv 0]
set target [lindex $argv 1]
set port [lindex $argv 2]
set pw $env(FOLIO_SFTP_PW)
spawn sftp -o ControlMaster=yes -o ControlPath=$sock -o ControlPersist=180 \
  -o ConnectTimeout=12 -o StrictHostKeyChecking=accept-new \
  -o PubkeyAuthentication=no -o NumberOfPasswordPrompts=1 -P $port $target
expect {
  -re "(?i)permission denied" { exit 11 }
  -re "(?i)could not resolve|name or service not known" { exit 12 }
  -re "(?i)assword:" { send -- "$pw\r"; exp_continue }
  "sftp>" { send -- "quit\r"; exit 0 }
  timeout { exit 13 }
  eof { exit 14 }
}
"#;
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(&path, body).ok()?;
    if let Ok(md) = fs::metadata(&path) {
        let mut perm = md.permissions();
        perm.set_mode(0o755);
        let _ = fs::set_permissions(&path, perm);
    }
    Some(path)
}

/// Is the multiplexed master connection for a password server alive?
fn password_master_alive(s: &SftpServer) -> bool {
    Command::new("ssh")
        .arg("-o")
        .arg(format!("ControlPath={}", ssh_control_path(s).to_string_lossy()))
        .arg("-O")
        .arg("check")
        .arg(s.target())
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Ensure a password server has a live authenticated master connection,
/// establishing it via `expect` (typing the Keychain password) if needed.
/// No-op for key/agent servers.
fn ensure_master(server: &SftpServer) -> Result<(), String> {
    if !server.use_password {
        return Ok(());
    }
    if password_master_alive(server) {
        return Ok(());
    }
    let pw = keychain_get_password(server)
        .ok_or_else(|| "No saved password — edit the server to set it.".to_string())?;
    let script = ensure_connect_expect().ok_or_else(|| "helper unavailable".to_string())?;
    let port = if server.port == 0 { 22 } else { server.port };
    let out = Command::new("expect")
        .arg(script)
        .arg(ssh_control_path(server))
        .arg(server.target())
        .arg(port.to_string())
        .env("FOLIO_SFTP_PW", pw)
        .output()
        .map_err(|e| format!("couldn't launch expect: {e}"))?;
    match out.status.code() {
        Some(0) => Ok(()),
        Some(11) => Err("Authentication failed — check the username and password.".into()),
        Some(12) => Err("Host not found.".into()),
        Some(13) => Err("Connection timed out.".into()),
        _ => Err("Couldn't connect to the server.".into()),
    }
}

/// Parse `[user@]host[:port]` (the part after `sftp://`) into a server. The
/// display name defaults to the host/alias.
pub(crate) fn parse_sftp_url(s: &str) -> Option<SftpServer> {
    // Drop any trailing path.
    let s = s.split('/').next().unwrap_or(s).trim();
    if s.is_empty() {
        return None;
    }
    let (user, hostport) = match s.split_once('@') {
        Some((u, h)) => (u.to_string(), h),
        None => (String::new(), s),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => {
            (h.to_string(), p.parse().unwrap_or(0))
        }
        _ => (hostport.to_string(), 0u16),
    };
    if host.is_empty() {
        return None;
    }
    Some(SftpServer {
        name: host.clone(),
        host,
        user,
        port,
        key: String::new(),
        use_password: false,
        auto_reopen: false,
    })
}

#[derive(Clone)]
pub(crate) struct SftpServersGlobal(pub(crate) Vec<SftpServer>);
impl gpui::Global for SftpServersGlobal {}

thread_local! {
    static ACTIVE_SERVERS: RefCell<Vec<SftpServer>> = const { RefCell::new(Vec::new()) };
}

/// The saved SFTP servers (read this in render code).
pub(crate) fn sftp_servers() -> Vec<SftpServer> {
    ACTIVE_SERVERS.with(|s| s.borrow().clone())
}

pub(crate) fn set_active_sftp_servers(list: Vec<SftpServer>) {
    ACTIVE_SERVERS.with(|c| *c.borrow_mut() = list);
}

/// Persist + broadcast a new server list to every window.
pub(crate) fn apply_sftp_servers(list: Vec<SftpServer>, cx: &mut App) {
    set_active_sftp_servers(list.clone());
    save_sftp_servers(&list);
    cx.set_global(SftpServersGlobal(list));
    cx.refresh_windows();
}

/// A per-server socket path for SSH connection multiplexing (ControlMaster), so
/// repeated listings/transfers reuse one authenticated connection.
fn ssh_control_path(s: &SftpServer) -> PathBuf {
    // Unix socket paths are capped near 104 bytes, so we can't use macOS's long
    // per-user temp dir (/var/folders/…/T). A short, stable /tmp name keyed by a
    // hash of the target stays well under the limit.
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.display().hash(&mut h);
    PathBuf::from(format!("/tmp/folio-ssh-{:016x}.sock", h.finish()))
}

/// Common `ssh`/`sftp` options for a server: multiplexing, non-interactive
/// (fail fast instead of hanging on a password prompt), trust-on-first-use host
/// keys, and an explicit key when in "configure in-app" mode.
fn ssh_options(s: &SftpServer, use_system: bool) -> Vec<String> {
    let cp = ssh_control_path(s);
    let mut o = vec![
        "-o".into(),
        format!("ControlPath={}", cp.to_string_lossy()),
        "-o".into(),
        "ConnectTimeout=12".into(),
        "-o".into(),
        "StrictHostKeyChecking=accept-new".into(),
    ];
    if s.use_password {
        // Password auth: reuse the authenticated master that `ensure_master`
        // established via expect; never prompt (fail fast if it's gone).
        o.push("-o".into());
        o.push("ControlMaster=no".into());
        o.push("-o".into());
        o.push("BatchMode=yes".into());
    } else {
        // Key/agent auth: multiplex directly, fail fast instead of prompting.
        o.push("-o".into());
        o.push("ControlMaster=auto".into());
        o.push("-o".into());
        o.push("ControlPersist=120".into());
        o.push("-o".into());
        o.push("BatchMode=yes".into());
        if !use_system && !s.key.trim().is_empty() {
            o.push("-o".into());
            o.push("IdentitiesOnly=yes".into());
            o.push("-i".into());
            o.push(s.key.trim().to_string());
        }
    }
    o
}

/// Single-quote a path for a remote POSIX shell command.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Run a shell command over ssh on `server` (reusing the multiplexed
/// connection). Used for operations sftp lacks (recursive delete, touch).
fn ssh_exec(server: &SftpServer, remote_cmd: &str, use_system: bool) -> Result<String, String> {
    ensure_master(server)?;
    let mut cmd = Command::new("ssh");
    for opt in ssh_options(server, use_system) {
        cmd.arg(opt);
    }
    if server.port != 0 {
        cmd.arg("-p").arg(server.port.to_string());
    }
    cmd.arg(server.target()).arg(remote_cmd);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let out = cmd.output().map_err(|e| format!("couldn't launch ssh: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(err
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("command failed")
            .to_string())
    }
}

/// Run a batch of sftp commands against `server`, returning stdout on success.
/// `use_system` selects auth mode (delegate to ~/.ssh vs. explicit key).
pub(crate) fn sftp_batch(server: &SftpServer, script: &str, use_system: bool) -> Result<String, String> {
    use std::io::Write;
    // Password servers: make sure the authenticated master is up first.
    ensure_master(server)?;
    let mut cmd = Command::new("sftp");
    cmd.arg("-b").arg("-"); // read commands from stdin
    for opt in ssh_options(server, use_system) {
        cmd.arg(opt);
    }
    if server.port != 0 {
        cmd.arg("-P").arg(server.port.to_string());
    }
    cmd.arg(server.target());
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("couldn't launch sftp: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(script.as_bytes());
        let _ = stdin.write_all(b"\nquit\n");
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        // Surface the most useful line (auth/host/connection failure).
        let msg = err
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("connection failed")
            .to_string();
        Err(msg)
    }
}

/// The server's default remote directory (the login home), via `sftp pwd`.
pub(crate) fn sftp_home(server: &SftpServer, use_system: bool) -> Result<String, String> {
    let out = sftp_batch(server, "pwd", use_system)?;
    // sftp prints: "Remote working directory: /home/user"
    for line in out.lines() {
        if let Some(p) = line.split_once("working directory:") {
            let path = p.1.trim();
            if !path.is_empty() {
                return Ok(path.to_string());
            }
        }
    }
    Ok("/".to_string())
}

/// List a remote directory, returning entries parsed from sftp's `ls -l`.
pub(crate) fn sftp_list(server: &SftpServer, path: &str, use_system: bool) -> Result<Vec<Entry>, String> {
    // Quote the path so spaces work; sftp treats the argument as a glob-free path.
    let script = format!("ls -la \"{}\"", path.replace('"', ""));
    let out = sftp_batch(server, &script, use_system)?;
    Ok(parse_sftp_ls(&out))
}

/// Create a remote directory.
pub(crate) fn sftp_mkdir(server: &SftpServer, path: &str, use_system: bool) -> Result<(), String> {
    sftp_batch(server, &format!("mkdir \"{}\"", path.replace('"', "")), use_system).map(|_| ())
}

/// Rename/move a remote path (same server).
pub(crate) fn sftp_rename(server: &SftpServer, from: &str, to: &str, use_system: bool) -> Result<(), String> {
    sftp_batch(
        server,
        &format!("rename \"{}\" \"{}\"", from.replace('"', ""), to.replace('"', "")),
        use_system,
    )
    .map(|_| ())
}

/// Upload a local file/folder into a remote directory (recursive for folders).
pub(crate) fn sftp_upload(
    server: &SftpServer,
    local: &Path,
    remote_dir: &str,
    use_system: bool,
) -> Result<(), String> {
    let l = local.to_string_lossy().replace('"', "");
    let name = local
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dest = format!("{}/{}", remote_dir.trim_end_matches('/'), name).replace('"', "");
    let recurse = if local.is_dir() { "-r " } else { "" };
    sftp_batch(server, &format!("put {recurse}\"{l}\" \"{dest}\""), use_system).map(|_| ())
}

/// Permanently delete a remote path (files or folders, recursively) via ssh.
pub(crate) fn sftp_delete(server: &SftpServer, path: &str, use_system: bool) -> Result<(), String> {
    ssh_exec(server, &format!("rm -rf {}", shell_quote(path)), use_system).map(|_| ())
}

/// Create an empty remote file via ssh `touch`.
pub(crate) fn sftp_touch(server: &SftpServer, path: &str, use_system: bool) -> Result<(), String> {
    ssh_exec(server, &format!("touch {}", shell_quote(path)), use_system).map(|_| ())
}

/// Parse sftp `ls -l` output into entries. Lines look like:
/// `drwxr-xr-x  2 1000 1000  4096 Jul 30 10:00 name` — 8 fixed fields + name.
/// The format is produced by the sftp client itself, so it's consistent across
/// remote operating systems.
pub(crate) fn parse_sftp_ls(out: &str) -> Vec<Entry> {
    let mut entries = Vec::new();
    for line in out.lines() {
        let line = line.trim_end();
        // Skip the echoed command ("sftp> ls …") and blank lines.
        if line.is_empty() || line.starts_with("sftp>") {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 9 {
            continue;
        }
        let perms = parts[0];
        // A permissions field starts with a type char (d/-/l/…); skip anything
        // that isn't a long-listing line (e.g. stray output).
        let first = perms.chars().next().unwrap_or(' ');
        if !matches!(first, 'd' | '-' | 'l' | 'c' | 'b' | 'p' | 's') || perms.len() < 10 {
            continue;
        }
        let is_dir = first == 'd';
        let size = parts[4].parse::<u64>().unwrap_or(0);
        let mut name = parts[8..].join(" ");
        // Symlinks list as "name -> target"; keep just the name.
        if first == 'l' {
            if let Some((n, _)) = name.split_once(" -> ") {
                name = n.to_string();
            }
        }
        if name == "." || name == ".." || name.is_empty() {
            continue;
        }
        entries.push(Entry {
            name,
            is_dir,
            size,
            modified: None,
            created: None,
            loaded: true,
            target: None,
        });
    }
    sort_default(&mut entries);
    entries
}

/// Persist saved servers, one per line (tab-separated fields).
fn save_sftp_servers(list: &[SftpServer]) {
    if let Some(file) = config_file("sftp_servers.txt") {
        if let Some(parent) = file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let body: String = list
            .iter()
            .map(|s| {
                format!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                    s.name.replace('\t', " "),
                    s.host.replace('\t', " "),
                    s.user.replace('\t', " "),
                    s.port,
                    s.key.replace('\t', " "),
                    s.use_password,
                    s.auto_reopen
                )
            })
            .collect();
        let _ = fs::write(&file, body);
    }
}

/// Load saved servers.
pub(crate) fn load_sftp_servers() -> Vec<SftpServer> {
    let mut out = Vec::new();
    if let Some(file) = config_file("sftp_servers.txt") {
        if let Ok(s) = fs::read_to_string(&file) {
            for line in s.lines() {
                let f: Vec<&str> = line.split('\t').collect();
                if f.len() < 2 || f[0].trim().is_empty() {
                    continue;
                }
                out.push(SftpServer {
                    name: f[0].to_string(),
                    host: f.get(1).unwrap_or(&"").to_string(),
                    user: f.get(2).unwrap_or(&"").to_string(),
                    port: f.get(3).and_then(|p| p.parse().ok()).unwrap_or(0),
                    key: f.get(4).unwrap_or(&"").to_string(),
                    use_password: f.get(5).map(|v| v.trim() == "true").unwrap_or(false),
                    auto_reopen: f.get(6).map(|v| v.trim() == "true").unwrap_or(false),
                });
            }
        }
    }
    out
}
