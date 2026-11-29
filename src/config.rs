use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::RECENTS_CAP;
use crate::keymap::{KeyAction, Keymap};
use crate::model::Group;
use crate::i18n::{self, Language, Locale, Strings};
use crate::prefs::Prefs;
use crate::theme::{IconBg, MenuStyle, Theme};

/// Update-check state shared between the Settings window (which drives the
/// "Check for Updates" button) and the main window (which shows the banner
/// and performs the install).
#[derive(Clone, PartialEq, Default)]
pub(crate) enum UpdateCheck {
    #[default]
    Idle,
    Checking,
    UpToDate,
    /// A newer tag (like "v0.2.7") is available to install.
    Available(String),
    /// The GitHub query failed (offline, rate limit, …).
    Failed,
    /// Settings asked the main window to download + install this tag now.
    Install(String),
}

#[derive(Clone, Default)]
pub(crate) struct UpdateCheckGlobal(pub(crate) UpdateCheck);
impl gpui::Global for UpdateCheckGlobal {}

/// Drives the update banner under the titlebar.
#[derive(Clone)]
pub(crate) enum UpdateStatus {
    /// A newer release (tag like "v0.2.4") is available to install.
    Available(String),
    /// The user clicked Update; we're downloading + verifying it now.
    Downloading(String),
    /// The install couldn't complete; carries a short reason.
    Failed(String),
}

// ----- persisted state -------------------------------------------------------

pub(crate) fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub(crate) fn config_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join("Library/Application Support/Folio"))
}

pub(crate) fn config_file(name: &str) -> Option<PathBuf> {
    Some(config_dir()?.join(name))
}

/// The directory to open on launch: the last-visited one if still valid,
/// otherwise the home directory.
pub(crate) fn load_last_dir() -> PathBuf {
    if let Some(path) = config_file("last_dir.txt") {
        if let Ok(saved) = fs::read_to_string(&path) {
            let dir = PathBuf::from(saved.trim());
            if dir.is_dir() {
                return dir;
            }
        }
    }
    home_dir()
}

pub(crate) fn save_last_dir(dir: &Path) {
    if let Some(path) = config_file("last_dir.txt") {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&path, dir.to_string_lossy().as_bytes());
    }
}

/// Read a newline-separated list of paths, keeping only ones that still exist.
pub(crate) fn read_path_list(name: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(file) = config_file(name) {
        if let Ok(contents) = fs::read_to_string(&file) {
            for line in contents.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let path = PathBuf::from(line);
                // Keep files too (bookmarks can be files); drop only stale paths.
                if path.exists() {
                    paths.push(path);
                }
            }
        }
    }
    paths
}

/// Read a newline-separated list of arbitrary strings (e.g. server URLs).
pub(crate) fn read_string_list(name: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(file) = config_file(name) {
        if let Ok(contents) = fs::read_to_string(&file) {
            for line in contents.lines() {
                let line = line.trim();
                if !line.is_empty() {
                    out.push(line.to_string());
                }
            }
        }
    }
    out
}

pub(crate) fn write_string_list(name: &str, items: &[String]) {
    if let Some(file) = config_file(name) {
        if let Some(parent) = file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&file, items.join("\n"));
    }
}

/// Read a single-line config value (trimmed), or `None` if absent/empty.
pub(crate) fn config_string(name: &str) -> Option<String> {
    let file = config_file(name)?;
    let s = fs::read_to_string(&file).ok()?;
    let s = s.trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Write a single-line config value.
pub(crate) fn write_config_string(name: &str, value: &str) {
    if let Some(file) = config_file(name) {
        if let Some(parent) = file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&file, value.as_bytes());
    }
}

// --- Update check (GitHub "latest release" → dismissible banner) ---

/// The GitHub repo whose latest release drives the update banner.
const GITHUB_REPO: &str = "WizenPainter/shuffle";
/// The stable "always the newest DMG" download link (same one the website uses).
pub(crate) const DMG_URL: &str = "https://github.com/WizenPainter/shuffle/releases/latest/download/Shuffle.dmg";

/// Parse a version like "v0.2.3" / "0.2.3" into numeric components for
/// comparison. `Vec<u32>` compares lexicographically, so [0,2,4] > [0,2,3].
/// Non-numeric junk in a component parses as 0 rather than failing.
pub(crate) fn parse_version(s: &str) -> Vec<u32> {
    s.trim()
        .trim_start_matches(['v', 'V'])
        .split('.')
        .map(|p| {
            p.chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse()
                .unwrap_or(0)
        })
        .collect()
}

/// Pull a top-level string field out of a JSON blob without a JSON dependency:
/// find `"key"`, then the first `"..."` after the following `:`. Good enough for
/// GitHub's `tag_name`; not a general JSON parser.
fn json_string_field(body: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let after_key = &body[body.find(&pat)? + pat.len()..];
    let after_colon = &after_key[after_key.find(':')? + 1..];
    let open = after_colon.find('"')? + 1;
    let rest = &after_colon[open..];
    let close = rest.find('"')?;
    Some(rest[..close].to_string())
}

/// Ask GitHub for the newest release tag (like "v0.2.6"). Blocking network
/// call — run it off the render thread.
pub(crate) fn fetch_latest_tag() -> Option<String> {
    let out = Command::new("curl")
        .args([
            "-sL",
            "--max-time",
            "8",
            "-H",
            "Accept: application/vnd.github+json",
            &format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest"),
        ])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let body = String::from_utf8_lossy(&out.stdout).into_owned();
    json_string_field(&body, "tag_name").map(|t| t.trim().to_string())
}

/// The Apple Developer Team that legitimately signs Folio. The self-updater
/// refuses to install a download signed by anyone else, so a tampered or
/// spoofed DMG can never replace the app.
const EXPECTED_TEAM_ID: &str = "Z69U4AQSH3";

/// A downloaded, mounted, and verified update, ready to be swapped in.
pub(crate) struct PreparedUpdate {
    dmg: PathBuf,
    mount: PathBuf,
    app: PathBuf,
}

impl PreparedUpdate {
    /// Unmount the update DMG (used on the error path).
    pub(crate) fn detach(&self) {
        let _ = Command::new("hdiutil")
            .args(["detach", "-quiet"])
            .arg(&self.mount)
            .status();
    }
}

/// The `.app` bundle the running process lives in (…/Folio.app), if it can be
/// located from the executable path.
pub(crate) fn current_app_bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.ancestors()
        .find(|a| a.extension().is_some_and(|e| e == "app"))
        .map(Path::to_path_buf)
}

/// Download the latest DMG, mount it, and verify the app inside is notarized and
/// signed by our Team ID. Returns the mounted, verified update or a short reason
/// on failure. Runs entirely off the UI thread.
pub(crate) fn download_and_verify_update(locale: Locale) -> Result<PreparedUpdate, String> {
    let strings = i18n::strings_for(locale);
    let dir = std::env::temp_dir().join("folio-update");
    let _ = fs::create_dir_all(&dir);
    let dmg = dir.join("Folio-latest.dmg");

    // Download (follow redirects, fail on HTTP errors, cap the time).
    let ok = Command::new("curl")
        .args(["-sL", "--fail", "--max-time", "180", "-o"])
        .arg(&dmg)
        .arg(DMG_URL)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        return Err(strings.update_download_failed.to_owned());
    }

    // Mount it read-only.
    let out = Command::new("hdiutil")
        .args(["attach", "-nobrowse", "-readonly", "-noverify"])
        .arg(&dmg)
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(strings.update_mount_failed.to_owned());
    }
    let mount = parse_hdiutil_mount(&String::from_utf8_lossy(&out.stdout))
        .ok_or_else(|| strings.update_volume_missing.to_owned())?;

    let app = mount.join("Folio.app");
    let prepared = PreparedUpdate { dmg, mount, app: app.clone() };
    if !app.exists() {
        prepared.detach();
        return Err(strings.update_app_missing.to_owned());
    }
    // Only install a download that is genuinely, verifiably ours.
    if let Err(e) = verify_app(&app, strings) {
        prepared.detach();
        return Err(e);
    }
    Ok(prepared)
}

/// Confirm `app` has a valid signature, passes Gatekeeper (i.e. is notarized),
/// and is signed by our Team ID. Any of these failing aborts the update.
fn verify_app(app: &Path, strings: &Strings) -> Result<(), String> {
    let sig_ok = Command::new("codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(app)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !sig_ok {
        return Err(strings.update_invalid_signature.to_owned());
    }

    let gatekeeper_ok = Command::new("spctl")
        .args(["-a", "-t", "exec", "-vv"])
        .arg(app)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !gatekeeper_ok {
        return Err(strings.update_not_notarized.to_owned());
    }

    // codesign prints the signing info to stderr.
    let info = Command::new("codesign")
        .args(["-dv", "--verbose=4"])
        .arg(app)
        .output()
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&info.stderr);
    let team_matches = text
        .lines()
        .any(|l| l.trim() == format!("TeamIdentifier={EXPECTED_TEAM_ID}"));
    if !team_matches {
        return Err(strings.update_unexpected_signer.to_owned());
    }
    Ok(())
}

/// Parse `hdiutil attach` output for the `/Volumes/…` mount point (the volume
/// name may contain spaces, so take everything from `/Volumes/` to line end).
fn parse_hdiutil_mount(output: &str) -> Option<PathBuf> {
    output.lines().find_map(|line| {
        line.find("/Volumes/")
            .map(|i| PathBuf::from(line[i..].trim_end()))
    })
}

/// Write and launch a detached helper that waits for this process to quit, then
/// replaces the installed bundle with the verified update and relaunches it. If
/// the replace fails (e.g. no write permission), it falls back to opening the
/// DMG so the user can install by hand. We must do this from a separate process
/// because a running app can't overwrite its own executable.
pub(crate) fn launch_swap_and_relaunch(bundle: &Path, ready: &PreparedUpdate) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let pid = std::process::id();
    let script = std::env::temp_dir().join("folio-selfupdate.sh");
    // $1 DEST bundle  $2 SRC app  $3 MOUNT  $4 DMG  $5 PID  $6 fallback URL
    // The swap NEVER deletes the old bundle — it renames it into the Trash
    // (Sparkle-style). Hard-deleting an app reads as an uninstall to macOS,
    // which revokes its TCC privacy grants and makes the updated app re-ask
    // for every folder permission. A rename keeps the identity alive, so
    // grants carry over. Both renames are atomic on the same volume.
    let body = r#"#!/bin/bash
DEST="$1"; SRC="$2"; MOUNT="$3"; DMG="$4"; PID="$5"; URL="$6"
# Wait (up to ~20s) for the old app to exit before touching its bundle.
for _ in $(seq 1 200); do kill -0 "$PID" 2>/dev/null || break; sleep 0.1; done
TRASH="$HOME/.Trash"
OLD="$TRASH/Folio-old-$$.app"
ok=""
if ditto "$SRC" "$DEST.updnew" 2>/dev/null; then
  # Defensive: a quarantined copy would launch translocated (and re-prompt).
  xattr -dr com.apple.quarantine "$DEST.updnew" 2>/dev/null
  # Move the old app aside (Trash first, sibling rename as fallback)…
  if ! mv "$DEST" "$OLD" 2>/dev/null; then
    OLD="${DEST%.app}.updold.app"
    mv "$DEST" "$OLD" 2>/dev/null
  fi
  # …then the new one into place; roll the old back if that fails.
  if [ ! -e "$DEST" ] && mv "$DEST.updnew" "$DEST" 2>/dev/null; then
    ok=1
  else
    [ -d "$OLD" ] && [ ! -e "$DEST" ] && mv "$OLD" "$DEST" 2>/dev/null
  fi
fi
if [ -n "$ok" ]; then
  hdiutil detach "$MOUNT" -quiet 2>/dev/null
  rm -f "$DMG" 2>/dev/null
  # If the Trash move had failed, try once more now; never hard-delete it.
  case "$OLD" in
    "$TRASH"/*) : ;;
    *) mv "$OLD" "$TRASH/Folio-old-$$.app" 2>/dev/null ;;
  esac
  open "$DEST"
else
  rm -rf "$DEST.updnew" 2>/dev/null
  hdiutil detach "$MOUNT" -quiet 2>/dev/null
  open "$DMG" 2>/dev/null || open "$URL" 2>/dev/null
fi
"#;
    fs::write(&script, body).map_err(|e| e.to_string())?;
    let _ = fs::set_permissions(&script, fs::Permissions::from_mode(0o755));

    Command::new("/bin/bash")
        .arg(&script)
        .arg(bundle)
        .arg(&ready.app)
        .arg(&ready.mount)
        .arg(&ready.dmg)
        .arg(pid.to_string())
        .arg(DMG_URL)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Load sidebar groups from `groups.txt`. A `[name]` line starts a group; the
/// lines after it are member paths, until the next `[name]`.
pub(crate) fn load_groups() -> Vec<Group> {
    let mut groups: Vec<Group> = Vec::new();
    if let Some(file) = config_file("groups.txt") {
        if let Ok(contents) = fs::read_to_string(&file) {
            for line in contents.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if let Some(name) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                    groups.push(Group { name: name.to_string(), paths: Vec::new() });
                } else if let Some(g) = groups.last_mut() {
                    g.paths.push(PathBuf::from(line));
                }
            }
        }
    }
    groups
}

/// Persist sidebar groups to `groups.txt`.
pub(crate) fn save_groups(groups: &[Group]) {
    if let Some(file) = config_file("groups.txt") {
        if let Some(parent) = file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut body = String::new();
        for g in groups {
            body.push('[');
            body.push_str(&g.name);
            body.push_str("]\n");
            for p in &g.paths {
                body.push_str(&p.to_string_lossy());
                body.push('\n');
            }
        }
        let _ = fs::write(&file, body);
    }
}

pub(crate) fn write_path_list(name: &str, paths: &[PathBuf]) {
    if let Some(file) = config_file(name) {
        if let Some(parent) = file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let body: Vec<String> = paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        let _ = fs::write(&file, body.join("\n"));
    }
}

/// Persist the active theme (all eleven colors as hex, one per line).
pub(crate) fn save_theme(t: &Theme) {
    if let Some(file) = config_file("theme.txt") {
        if let Some(parent) = file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let v = [
            t.bg, t.sidebar, t.surface, t.hover, t.selected, t.border, t.border_strong, t.text,
            t.text_muted, t.text_dim, t.accent,
        ];
        let body: String = v.iter().map(|c| format!("{c:06x}\n")).collect();
        let _ = fs::write(&file, body);
    }
}

/// Load the saved theme, falling back to the default if absent/corrupt.
pub(crate) fn load_theme() -> Theme {
    if let Some(file) = config_file("theme.txt") {
        if let Ok(s) = fs::read_to_string(&file) {
            let v: Vec<u32> = s
                .lines()
                .filter_map(|l| u32::from_str_radix(l.trim(), 16).ok())
                .collect();
            if v.len() == 11 {
                return Theme {
                    bg: v[0],
                    sidebar: v[1],
                    surface: v[2],
                    hover: v[3],
                    selected: v[4],
                    border: v[5],
                    border_strong: v[6],
                    text: v[7],
                    text_muted: v[8],
                    text_dim: v[9],
                    accent: v[10],
                };
            }
        }
    }
    Theme::default()
}

/// Persist the menu style.
pub(crate) fn save_menu_style(m: &MenuStyle) {
    if let Some(file) = config_file("menu.txt") {
        if let Some(parent) = file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let body = format!(
            "bg={:06x}\ntext={:06x}\nopacity={}\nfont_px={}\ncustom={}\n",
            m.bg, m.text, m.opacity, m.font_px, m.custom
        );
        let _ = fs::write(&file, body);
    }
}

/// Load the saved menu style, falling back to defaults for missing fields.
pub(crate) fn load_menu_style() -> MenuStyle {
    let mut m = MenuStyle::default();
    if let Some(file) = config_file("menu.txt") {
        if let Ok(s) = fs::read_to_string(&file) {
            for line in s.lines() {
                let Some((k, v)) = line.split_once('=') else {
                    continue;
                };
                let (k, v) = (k.trim(), v.trim());
                match k {
                    "bg" => {
                        if let Ok(c) = u32::from_str_radix(v, 16) {
                            m.bg = c;
                        }
                    }
                    "text" => {
                        if let Ok(c) = u32::from_str_radix(v, 16) {
                            m.text = c;
                        }
                    }
                    "opacity" => {
                        if let Ok(n) = v.parse::<u8>() {
                            m.opacity = n.min(100);
                        }
                    }
                    "font_px" => {
                        if let Ok(n) = v.parse::<f32>() {
                            m.font_px = n.clamp(9.0, 24.0);
                        }
                    }
                    "custom" => m.custom = v == "true",
                    _ => {}
                }
            }
        }
    }
    m
}

/// Persist preferences as `key=value` lines.
pub(crate) fn save_prefs(p: &Prefs) {
    if let Some(file) = config_file("prefs.txt") {
        if let Some(parent) = file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let body = format!(
            "terminal={}\nterm_history={}\npreview={}\npreview_pages={}\ninfo={}\nshow_parent={}\nsidebar_collapsed={}\nrecent_limit={}\npalette_history={}\ngroups_enabled={}\nshow_filter_button={}\nshow_fps={}\nscript_actions={}\nssh_use_system={}\nssh_configured={}\nwaterfall={}\npalette_opacity={}\nshow_hidden={}\nsettings_in_tab={}\ndouble_click_folders={}\nenter_opens={}\ngroup_by_kind={}\nfolders_first={}\nlanguage={}\n",
            p.terminal, p.term_history, p.preview, p.preview_pages, p.info, p.show_parent, p.sidebar_collapsed, p.recent_limit, p.palette_history, p.groups_enabled, p.show_filter_button, p.show_fps, p.script_actions, p.ssh_use_system, p.ssh_configured, p.waterfall, p.palette_opacity, p.show_hidden, p.settings_in_tab, p.double_click_folders, p.enter_opens, p.group_by_kind, p.folders_first, p.language.key()
        );
        let _ = fs::write(&file, body);
    }
}

/// Persist the keymap as `action=keystroke` lines (empty = unbound).
pub(crate) fn save_keymap(k: &Keymap) {
    if let Some(file) = config_file("keymap.txt") {
        if let Some(parent) = file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut body = String::from(KEYMAP_VERSION_LINE);
        body.push('\n');
        body.extend(KeyAction::ALL.iter().map(|a| format!("{}={}\n", a.key(), k.get(*a).unwrap_or(""))));
        let _ = fs::write(&file, body);
    }
}

/// Persist the active icon-pack folder (empty = none).
pub(crate) fn save_icon_pack(p: &Option<PathBuf>) {
    if let Some(file) = config_file("icon_pack.txt") {
        if let Some(parent) = file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let body = p.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        let _ = fs::write(&file, body);
    }
}

/// Persist the app-icon background choice.
pub(crate) fn save_icon_bg(bg: &IconBg) {
    if let Some(file) = config_file("app_icon.txt") {
        if let Some(parent) = file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let body = match bg {
            IconBg::Default => String::new(),
            IconBg::Color(c) => format!("color={c:06x}"),
            IconBg::Image(p) => format!("image={}", p.to_string_lossy()),
        };
        let _ = fs::write(&file, body);
    }
}

/// Load the saved app-icon background choice.
pub(crate) fn load_icon_bg() -> IconBg {
    let Some(file) = config_file("app_icon.txt") else {
        return IconBg::Default;
    };
    let Ok(s) = fs::read_to_string(&file) else {
        return IconBg::Default;
    };
    let s = s.trim();
    if let Some(hex) = s.strip_prefix("color=") {
        if let Ok(c) = u32::from_str_radix(hex.trim(), 16) {
            return IconBg::Color(c);
        }
    } else if let Some(path) = s.strip_prefix("image=") {
        let p = PathBuf::from(path.trim());
        if p.is_file() {
            return IconBg::Image(p);
        }
    }
    IconBg::Default
}

/// Copy an uploaded background image into the config dir so it persists, and
/// return the stored path.
pub(crate) fn store_icon_bg_image(src: &Path) -> Option<PathBuf> {
    let ext = src.extension().and_then(|e| e.to_str()).unwrap_or("png");
    let dest = config_file(&format!("app_icon_bg.{ext}"))?;
    if let Some(parent) = dest.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::copy(src, &dest).ok()?;
    Some(dest)
}

/// Load the saved icon-pack folder, if it still exists.
pub(crate) fn load_icon_pack() -> Option<PathBuf> {
    let file = config_file("icon_pack.txt")?;
    let s = fs::read_to_string(&file).ok()?;
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let p = PathBuf::from(s);
    p.is_dir().then_some(p)
}

/// Load the keymap, starting from defaults and applying saved overrides.
/// First line of keymap.txt since v2. Files without it come from before
/// most actions had defaults: there an empty value just meant "unbound by
/// default", so it's ignored rather than unbinding the new default.
const KEYMAP_VERSION_LINE: &str = "#v2";

pub(crate) fn load_keymap() -> Keymap {
    let mut k = Keymap::defaults();
    if let Some(file) = config_file("keymap.txt") {
        if let Ok(s) = fs::read_to_string(&file) {
            let versioned = s.lines().next() == Some(KEYMAP_VERSION_LINE);
            for line in s.lines() {
                let Some((name, val)) = line.split_once('=') else {
                    continue;
                };
                if let Some(a) = KeyAction::ALL.iter().copied().find(|a| a.key() == name.trim()) {
                    let v = match (a, val.trim()) {
                        (KeyAction::ToggleHidden, "cmd->" | "cmd-shift->") => "cmd-shift-.",
                        (_, v) => v,
                    };
                    if v.is_empty() && !versioned {
                        continue;
                    }
                    k.set(a, if v.is_empty() { None } else { Some(v.to_string()) });
                }
            }
        }
    }
    k
}

/// Load saved preferences over the defaults.
pub(crate) fn load_prefs() -> Prefs {
    let mut p = Prefs::default();
    if let Some(file) = config_file("prefs.txt") {
        if let Ok(s) = fs::read_to_string(&file) {
            for line in s.lines() {
                let Some((k, v)) = line.split_once('=') else {
                    continue;
                };
                let on = v.trim() == "true";
                match k.trim() {
                    "language" => {
                        if let Some(language) = Language::from_key(v) {
                            p.language = language;
                        }
                    }
                    "terminal" => p.terminal = on,
                    "term_history" => p.term_history = on,
                    "preview" => p.preview = on,
                    "preview_pages" => p.preview_pages = on,
                    "info" => p.info = on,
                    "show_parent" => p.show_parent = on,
                    "sidebar_collapsed" => p.sidebar_collapsed = on,
                    "recent_limit" => {
                        if let Ok(n) = v.trim().parse::<usize>() {
                            p.recent_limit = n.min(RECENTS_CAP);
                        }
                    }
                    "palette_history" => p.palette_history = on,
                    "groups_enabled" => p.groups_enabled = on,
                    "show_filter_button" => p.show_filter_button = on,
                    "show_fps" => p.show_fps = on,
                    "script_actions" => p.script_actions = on,
                    "ssh_use_system" => p.ssh_use_system = on,
                    "ssh_configured" => p.ssh_configured = on,
                    "waterfall" => p.waterfall = on,
                    "show_hidden" => p.show_hidden = on,
                    "settings_in_tab" => p.settings_in_tab = on,
                    "double_click_folders" => p.double_click_folders = on,
                    "enter_opens" => p.enter_opens = on,
                    "group_by_kind" => p.group_by_kind = on,
                    "folders_first" => p.folders_first = on,
                    "palette_opacity" => {
                        if let Ok(n) = v.trim().parse::<u8>() {
                            p.palette_opacity = n.clamp(20, 100);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    p
}
