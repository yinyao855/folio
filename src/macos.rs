use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use gpui::{AnyElement, div, ImageSource, img, prelude::*, px, RenderImage, rgb, Window};
use objc2::{AllocAnyThread, define_class, MainThreadOnly};
use objc2::runtime::NSObjectProtocol;
use objc2_app_kit::{
    NSBitmapImageRep, NSCompositingOperation, NSDeviceRGBColorSpace, NSDraggingContext,
    NSDraggingSession, NSDraggingSource, NSDragOperation, NSGraphicsContext, NSImage, NSWorkspace,
};
use objc2_foundation::{NSData, NSObject, NSString, NSURL};

use crate::config::{config_dir, home_dir};
use crate::model::{CloudKind, CloudSync, FILE_KEY, FOLDER_KEY, SF_DATALESS};
use crate::search::KindClass;
use crate::theme::{decode_image_file, pack_icon_path, theme};

/// Eject (or, for network shares, unmount) the volume mounted at `path`.
/// Returns an error message on failure (e.g. "in use by …").
pub(crate) fn eject_mount(path: &Path) -> Result<(), String> {
    let run = |verb: &str| {
        Command::new("diskutil")
            .arg(verb)
            .arg(path)
            .output()
            .map_err(|e| e.to_string())
            .and_then(|o| {
                if o.status.success() {
                    Ok(())
                } else {
                    let mut msg = String::from_utf8_lossy(&o.stderr).trim().to_string();
                    if msg.is_empty() {
                        msg = String::from_utf8_lossy(&o.stdout).trim().to_string();
                    }
                    Err(msg.lines().last().unwrap_or("unknown error").to_string())
                }
            })
    };
    // `eject` takes the whole physical disk (all its partitions) offline, as
    // Finder does; shares and some images only support `unmount`.
    run("eject").or_else(|e| if path.exists() { run("unmount").map_err(|_| e) } else { Ok(()) })
}

/// Preview files with Quick Look (the same viewer as pressing Space).
pub(crate) fn quick_look_paths(paths: &[PathBuf]) {
    if paths.is_empty() {
        return;
    }
    let _ = Command::new("qlmanage")
        .arg("-p")
        .args(paths)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// Put files on the general pasteboard as file URLs — Finder, Terminal, and
/// every other app understand a paste after this (same writer the drag-out
/// code uses).
pub(crate) fn copy_files_to_pasteboard(paths: &[PathBuf]) -> isize {
    use objc2::runtime::ProtocolObject;
    use objc2_app_kit::{NSPasteboard, NSPasteboardWriting};
    use objc2_foundation::NSArray;
    let pb = NSPasteboard::generalPasteboard();
    let _ = pb.clearContents();
    let urls: Vec<_> = paths
        .iter()
        .map(|p| NSURL::fileURLWithPath(&NSString::from_str(&p.to_string_lossy())))
        .collect();
    let writers: Vec<&ProtocolObject<dyn NSPasteboardWriting>> =
        urls.iter().map(|u| ProtocolObject::from_ref(&**u)).collect();
    let _ = pb.writeObjects(&NSArray::from_slice(&writers));
    pb.changeCount()
}

pub(crate) fn pasteboard_change_count() -> isize {
    objc2_app_kit::NSPasteboard::generalPasteboard().changeCount()
}

/// Read file URLs off the general pasteboard (whatever Copy above — or
/// Finder's ⌘C — put there).
pub(crate) fn pasteboard_file_paths() -> Vec<PathBuf> {
    use objc2_app_kit::NSPasteboard;
    let pb = NSPasteboard::generalPasteboard();
    let Some(items) = pb.pasteboardItems() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items.iter() {
        let Some(s) = item.stringForType(&NSString::from_str("public.file-url")) else {
            continue;
        };
        if let Some(p) = file_url_to_path(&s.to_string()) {
            if p.symlink_metadata().is_ok() {
                out.push(p);
            }
        }
    }
    out
}

/// "file:///Users/x/My%20File.txt" → PathBuf (strips the host, percent-decodes).
fn file_url_to_path(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?;
    // Skip a host component if present (file://localhost/…).
    let rest = if rest.starts_with('/') {
        rest
    } else {
        &rest[rest.find('/')?..]
    };
    let hex = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let bytes = rest.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    let s = String::from_utf8(out).ok()?;
    if s.is_empty() || s == "/" {
        None
    } else {
        Some(PathBuf::from(s.trim_end_matches('/')))
    }
}

// ----- user shell-script actions (the "Scripts" extension point) -----

/// A user-provided shell-script action discovered in the Scripts folder. The
/// user drops an executable script there; Folio offers it in the right-click
/// menu for matching items and runs it with the selected paths as arguments.
pub(crate) struct ScriptAction {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    /// Type matchers (OR'd): `any`, `folder`/`file`, a kind word (image/video/
    /// pdf/…), or a bare extension (`png`).
    pub(crate) types: Vec<String>,
}

/// The folder scripts live in: `…/Application Support/Folio/actions`.
fn script_actions_dir() -> Option<PathBuf> {
    config_dir().map(|d| d.join("actions"))
}

/// A regular file the current user can execute (a runnable script).
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match fs::metadata(path) {
        Ok(m) => m.is_file() && (m.permissions().mode() & 0o111 != 0),
        Err(_) => false,
    }
}

/// Match a `@folio.KEY: value` metadata line (case-insensitive key).
fn script_header_value(line: &str, key: &str) -> Option<String> {
    let prefix = format!("@folio.{key}:");
    line.to_lowercase()
        .starts_with(&prefix)
        .then(|| line[prefix.len()..].trim().to_string())
}

/// Read a script's leading metadata: display name (defaults to the file stem)
/// and the item types it applies to (defaults to `any`).
fn parse_script_header(path: &Path, fname: &str) -> (String, Vec<String>) {
    let mut name = fname.rsplit_once('.').map(|(s, _)| s).unwrap_or(fname).to_string();
    let mut types = vec!["any".to_string()];
    if let Ok(f) = fs::File::open(path) {
        for line in BufReader::new(f).lines().take(40).map_while(Result::ok) {
            let Some(rest) = line.trim().strip_prefix('#') else {
                continue;
            };
            let rest = rest.trim();
            if let Some(v) = script_header_value(rest, "name") {
                if !v.is_empty() {
                    name = v;
                }
            } else if let Some(v) = script_header_value(rest, "types") {
                let parsed: Vec<String> = v
                    .split(',')
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect();
                if !parsed.is_empty() {
                    types = parsed;
                }
            }
        }
    }
    (name, types)
}

/// Scan the Scripts folder for executable actions. Cheap (small folder), called
/// when a context menu opens. Skips dotfiles, the README, and non-executables.
pub(crate) fn discover_script_actions() -> Vec<ScriptAction> {
    let Some(dir) = script_actions_dir() else {
        return Vec::new();
    };
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let path = e.path();
        let fname = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if fname.starts_with('.') || fname.eq_ignore_ascii_case("readme.md") {
            continue;
        }
        if !is_executable_file(&path) {
            continue;
        }
        let (name, types) = parse_script_header(&path, &fname);
        out.push(ScriptAction { name, path, types });
    }
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    out
}

/// Whether a script action applies to an item of this name/kind.
pub(crate) fn script_action_applies(a: &ScriptAction, name: &str, is_dir: bool) -> bool {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase());
    a.types.iter().any(|t| match t.as_str() {
        "any" | "*" | "all" => true,
        "folder" | "dir" | "directory" => is_dir,
        "file" => !is_dir,
        other => match KindClass::from_word(other) {
            Some(k) => k.matches(name, is_dir),
            None => ext.as_deref() == Some(other),
        },
    })
}

/// Create the Scripts folder (and, on first creation, a README + a couple of
/// safe example scripts) and return its path. Idempotent.
pub(crate) fn ensure_scripts_dir() -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let dir = script_actions_dir()?;
    let fresh = !dir.exists();
    fs::create_dir_all(&dir).ok()?;
    if fresh {
        let readme = r#"# Folio — Script Actions

Drop an **executable** script in this folder and Folio shows it in the
right-click menu for matching items. The selected paths are passed as arguments
(`"$@"`), and also as `$FOLIO_PATHS` (newline-separated) with `$FOLIO_DIR`
set to the current folder.

Add an optional metadata header (any comment style) to control how it appears:

    # @folio.name: Optimize Image
    # @folio.types: png,jpg,jpeg      # extensions, or: image video audio pdf
    #                                   # doc archive code app folder file any

- No `name` → the file's name is used.
- No `types` → shows for everything (`any`).
- The file must be executable: `chmod +x "your script"`.

Turn the feature on in Settings → Script Actions.
"#;
        let _ = fs::write(dir.join("README.md"), readme);

        let copy_path = "#!/bin/bash\n# @folio.name: Copy Path\n# @folio.types: any\nprintf '%s' \"$1\" | pbcopy\n";
        let open_term = "#!/bin/bash\n# @folio.name: Open in Terminal\n# @folio.types: folder\nopen -a Terminal \"$1\"\n";
        for (fname, body) in [("Copy Path.sh", copy_path), ("Open in Terminal.sh", open_term)] {
            let p = dir.join(fname);
            if fs::write(&p, body).is_ok() {
                if let Ok(md) = fs::metadata(&p) {
                    let mut perm = md.permissions();
                    perm.set_mode(0o755);
                    let _ = fs::set_permissions(&p, perm);
                }
            }
        }
    }
    Some(dir)
}

/// Path to the bundled `removebg` Swift helper, if it was compiled in.
pub(crate) fn removebg_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let cand = exe.parent()?.join("removebg");
    cand.exists().then_some(cand)
}

/// Parent-side cap on one `cloudctl` run: the helper's own deadline (300 s for
/// a third-party download) plus slack. Only reached if the helper wedges.
pub(crate) const CLOUDCTL_DEADLINE: Duration = Duration::from_secs(330);

/// Run `cmd` to completion, but kill and reap it if it's still running after
/// `limit`. Returns `Err` with the helper's message (stderr) on failure, or a
/// timeout message.
pub(crate) fn run_with_deadline(mut cmd: Command, limit: Duration) -> Result<(), String> {
    use std::io::Read;
    let mut child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    // Drain stderr on a thread so a chatty child can't block on a full pipe.
    let mut stderr = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(e) = stderr.as_mut() {
            let _ = e.read_to_string(&mut s);
        }
        s
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if start.elapsed() >= limit => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(e.to_string()),
        }
    };
    let err = reader.join().unwrap_or_default();
    match status {
        None => Err("timed out talking to the cloud provider".into()),
        Some(st) if st.success() => Ok(()),
        Some(_) => Err(err.trim().lines().last().unwrap_or("failed").to_string()),
    }
}

/// Path to the bundled `cloudctl` Swift helper (download/evict cloud files).
pub(crate) fn cloudctl_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let cand = exe.parent()?.join("cloudctl");
    cand.exists().then_some(cand)
}

/// A folder's visible entries → (size, mtime, online-only), for spotting when
/// a cloud provider has changed anything in it. Hidden files are skipped
/// (`.DS_Store` churns on its own and providers don't sync it).
type CloudFingerprint = BTreeMap<OsString, (u64, Option<SystemTime>, bool)>;

pub(crate) fn cloud_fingerprint(dir: &Path) -> CloudFingerprint {
    use std::os::macos::fs::MetadataExt;
    let mut out = BTreeMap::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name();
            if name.as_encoded_bytes().first() == Some(&b'.') || name == "Icon\r" {
                continue;
            }
            if let Ok(m) = fs::symlink_metadata(e.path()) {
                out.insert(name, (m.len(), m.modified().ok(), m.st_flags() & SF_DATALESS != 0));
            }
        }
    }
    out
}

/// How many entries differ (added, removed, or changed) between two snapshots.
pub(crate) fn fingerprint_diff(a: &CloudFingerprint, b: &CloudFingerprint) -> usize {
    let changed = a.iter().filter(|(k, v)| b.get(*k) != Some(v)).count();
    changed + b.keys().filter(|k| !a.contains_key(*k)).count()
}

/// Items in `dir` mid-download/upload, per the `cloudctl status` helper.
pub(crate) fn cloud_busy_count(tool: &Path, dir: &Path) -> usize {
    Command::new(tool)
        .arg("status")
        .arg(dir)
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().strip_prefix("busy ").and_then(|n| n.parse().ok()))
        .unwrap_or(0)
}

/// Friendly name of the cloud store holding `path` ("Dropbox", "OneDrive",
/// "iCloud Drive", …), for menu labels and sync notices.
pub(crate) fn cloud_provider_name(path: &Path) -> String {
    let cs = home_dir().join("Library/CloudStorage");
    match path.strip_prefix(&cs).ok().and_then(|r| r.components().next()) {
        Some(c) => pretty_cloud_name(&c.as_os_str().to_string_lossy()),
        None => "iCloud Drive".to_string(),
    }
}

/// Which cloud store `path` lives in, or `None` if it isn't under one. iCloud
/// Drive is `~/Library/Mobile Documents`; third-party File Provider stores live
/// under `~/Library/CloudStorage`.
pub(crate) fn cloud_kind(path: &Path) -> Option<CloudKind> {
    let home = home_dir();
    if path.starts_with(home.join("Library/Mobile Documents")) {
        return Some(CloudKind::ICloud);
    }
    if path.starts_with(home.join("Library/CloudStorage")) {
        return Some(CloudKind::Provider);
    }
    None
}

/// Whether `path` is an online-only cloud placeholder (kernel `SF_DATALESS`).
/// Whether marquee debug logging is on (`FOLIO_MARQUEE_LOG=1`).
pub(crate) fn mq_log() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("FOLIO_MARQUEE_LOG").is_some())
}

pub(crate) fn is_dataless(path: &Path) -> bool {
    use std::os::macos::fs::MetadataExt;
    fs::metadata(path)
        .map(|m| m.st_flags() & SF_DATALESS != 0)
        .unwrap_or(false)
}

/// `SF_DATALESS` cache for render, keyed by path with a short TTL. The flag
/// isn't reliably captured during bulk directory enumeration (it lags on a
/// background thread), so the badge reads it lazily here instead. The stat is a
/// local metadata read (cloud placeholders live on-disk; only their bytes are
/// remote), so it's fast on the main thread — no network blocking like a dead
/// mount, hence no background dance.
pub(crate) static DATALESS_STAT: OnceLock<Mutex<HashMap<PathBuf, (bool, Instant)>>> = OnceLock::new();

pub(crate) fn cached_dataless(path: &Path) -> bool {
    const TTL: Duration = Duration::from_secs(3);
    let map = DATALESS_STAT.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some((v, at)) = map.lock().unwrap().get(path).copied() {
        if at.elapsed() <= TTL {
            return v;
        }
    }
    let v = is_dataless(path);
    let mut m = map.lock().unwrap();
    // Bounded: past the cap, drop expired entries (and if that's not enough,
    // everything — it's only a 3 s TTL cache).
    if m.len() >= DATALESS_STAT_CAP {
        m.retain(|_, (_, at)| at.elapsed() <= TTL);
        if m.len() >= DATALESS_STAT_CAP {
            m.clear();
        }
    }
    m.insert(path.to_path_buf(), (v, Instant::now()));
    v
}

/// Most paths `DATALESS_STAT` holds.
const DATALESS_STAT_CAP: usize = 20_000;

/// Files to act on for a cloud download/evict: `path` itself when it's a file,
/// or the matching descendants when it's a folder. `want_dataless` selects
/// online-only files (download) or materialized ones (evict). Capped at `cap`
/// so a huge tree can't spawn an unbounded number of helper calls.
pub(crate) fn collect_cloud_files(path: &Path, want_dataless: bool, cap: usize) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    if path.is_file() {
        if is_dataless(path) == want_dataless {
            out.push(path.to_path_buf());
        }
        return out;
    }
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if out.len() >= cap {
            break;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            if out.len() >= cap {
                break;
            }
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(e.path()),
                Ok(t) if t.is_file() => {
                    let p = e.path();
                    if is_dataless(&p) == want_dataless {
                        out.push(p);
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// Installed terminal emulators, for the "Open in …" services.
pub(crate) fn installed_terminals() -> Vec<(&'static str, PathBuf)> {
    [
        ("Terminal", "/System/Applications/Utilities/Terminal.app"),
        ("iTerm", "/Applications/iTerm.app"),
        ("Ghostty", "/Applications/Ghostty.app"),
        ("kitty", "/Applications/kitty.app"),
        ("WezTerm", "/Applications/WezTerm.app"),
        ("Warp", "/Applications/Warp.app"),
        ("Alacritty", "/Applications/Alacritty.app"),
    ]
    .into_iter()
    .filter(|(_, p)| Path::new(p).exists())
    .map(|(n, p)| (n, PathBuf::from(p)))
    .collect()
}

/// Applications that can open `path`, via LaunchServices (Finder's "Open With").
pub(crate) fn apps_for_file(path: &Path) -> Vec<(String, PathBuf, bool)> {
    let Some(s) = path.to_str() else {
        return Vec::new();
    };
    let ns = NSString::from_str(s);
    let url = NSURL::fileURLWithPath(&ns);
    let ws = NSWorkspace::sharedWorkspace();
    let default_path = ws.URLForApplicationToOpenURL(&url).and_then(|app| app.path());
    let arr = ws.URLsForApplicationsToOpenURL(&url);
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for i in 0..arr.count() {
        let u = arr.objectAtIndex(i);
        if let Some(p) = u.path() {
            let pb = PathBuf::from(p.to_string());
            let name = pb
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !name.is_empty() && seen.insert(name.clone()) {
                let is_default = default_path.as_deref() == Some(&*p);
                out.push((name, pb, is_default));
            }
        }
        if out.len() >= 16 {
            break;
        }
    }
    out.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    out
}

/// Build the icon element for an entry: a real macOS file-type icon when we can
/// fetch one, otherwise an emoji fallback. Directories always use the folder
/// emoji (per design — folder icon stays as-is for now).
pub(crate) fn icon_element(path: &Path, is_dir: bool) -> AnyElement {
    icon_element_sized(path, is_dir, 16.0)
}

/// Wrap a file icon with a small corner badge showing its cloud-sync state:
/// a cloud for online-only files, a rotating arrow while downloading. Local
/// (fully-present) files get no badge. `badge` is the badge diameter in px.
pub(crate) fn cloud_badged_icon(icon: AnyElement, cloud: CloudSync, badge: f32) -> AnyElement {
    if cloud == CloudSync::Local {
        return icon;
    }
    let t = theme();
    // A small corner chip. `☁`/`↻` aren't in the UI font (they render blank),
    // so use a solid colored disc with a glyph the app already draws: `▾`
    // (points down = "download this") in blue for online-only, amber while a
    // download/evict is in flight. A ring in the surface color separates it.
    let (bg, glyph) = match cloud {
        CloudSync::OnlineOnly => (0x3b82f6u32, "\u{25BE}"), // blue ▾ — online-only
        CloudSync::Syncing => (0xf59e0bu32, "\u{25BE}"),    // amber ▾ — working
        CloudSync::Local => unreachable!(),
    };
    div()
        .relative()
        .flex()
        .child(icon)
        .child(
            div()
                .absolute()
                .bottom(px(-3.0))
                .right(px(-4.0))
                .w(px(badge))
                .h(px(badge))
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .bg(rgb(bg))
                .border_1()
                .border_color(rgb(t.bg))
                .text_size(px(badge * 0.64))
                .text_color(rgb(0xffffff))
                .child(glyph),
        )
        .into_any_element()
}

/// Like [`icon_element`] but at an explicit pixel size (for the icon/gallery views).
pub(crate) fn icon_element_sized(path: &Path, is_dir: bool, size: f32) -> AnyElement {
    // Cache-only lookup — never build on the render thread. Directories use the
    // shared generic folder icon (built synchronously at startup, so no emoji
    // placeholder). Files use their type-specific icon once the background
    // pre-warm has it, otherwise the shared generic file icon.
    let handle = if is_dir {
        lookup_cached(FOLDER_KEY)
    } else {
        lookup_icon(path).or_else(|| lookup_cached(FILE_KEY))
    };
    if let Some(handle) = handle {
        return img(ImageSource::Render(handle))
            .w(px(size))
            .h(px(size))
            .into_any_element();
    }
    // Last resort only if the base icons couldn't be built.
    div()
        .child(if is_dir { "📁" } else { "📄" })
        .into_any_element()
}

thread_local! {
    // File icons are keyed by lowercase extension, app icons by bundle path.
    // `None` records "couldn't build one" to avoid retrying.
    pub(crate) static ICON_CACHE: RefCell<HashMap<String, Option<Arc<RenderImage>>>> =
        RefCell::new(HashMap::new());
}

pub(crate) fn icon_key(path: &Path) -> Option<String> {
    let key = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())?;
    if key.is_empty() {
        None
    } else {
        Some(key)
    }
}

/// Read a previously-built icon from the cache by its key. Never builds.
fn lookup_cached(key: &str) -> Option<Arc<RenderImage>> {
    ICON_CACHE.with(|cache| cache.borrow().get(key).cloned().flatten())
}

pub(crate) fn app_icon_key(app: &Path) -> String {
    format!("\u{0}app:{}", app.to_string_lossy())
}

pub(crate) fn lookup_app_icon(app: &Path) -> Option<Arc<RenderImage>> {
    lookup_cached(&app_icon_key(app))
}

pub(crate) fn has_app_icon_cached(app: &Path) -> bool {
    ICON_CACHE.with(|cache| cache.borrow().contains_key(&app_icon_key(app)))
}

pub(crate) fn store_app_icon(app: &Path, icon: Option<Arc<RenderImage>>) {
    ICON_CACHE.with(|cache| cache.borrow_mut().insert(app_icon_key(app), icon));
}

/// Read a previously-built file icon from the cache (keyed by extension). Never
/// builds, so it's safe to call every frame from `render`.
fn lookup_icon(path: &Path) -> Option<Arc<RenderImage>> {
    let key = icon_key(path)?;
    lookup_cached(&key)
}

/// A guaranteed-plain folder whose icon is the generic macOS folder icon (our
/// own config dir — we create it, so it never has a custom icon).
pub(crate) fn folder_dir_path() -> PathBuf {
    let dir = config_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
    let _ = fs::create_dir_all(&dir);
    dir
}

/// A guaranteed-plain, extensionless file whose icon is the generic macOS
/// document icon.
fn file_probe_path() -> PathBuf {
    let probe = folder_dir_path().join("icon_probe");
    if !probe.exists() {
        let _ = fs::write(&probe, b"");
    }
    probe
}

/// Build the generic folder + file icons synchronously (a few ms, once) so the
/// very first render shows real Finder icons — no emoji placeholder / swap.
pub(crate) fn ensure_base_icons() {
    if ICON_CACHE.with(|c| !c.borrow().contains_key(FOLDER_KEY)) {
        let icon = pack_icon_path(FOLDER_KEY)
            .and_then(|p| decode_image_file(&p))
            .or_else(|| build_macos_icon(&folder_dir_path()));
        ICON_CACHE.with(|c| {
            c.borrow_mut().insert(FOLDER_KEY.to_string(), icon);
        });
    }
    if ICON_CACHE.with(|c| !c.borrow().contains_key(FILE_KEY)) {
        let icon = pack_icon_path(FILE_KEY)
            .and_then(|p| decode_image_file(&p))
            .or_else(|| build_macos_icon(&file_probe_path()));
        ICON_CACHE.with(|c| {
            c.borrow_mut().insert(FILE_KEY.to_string(), icon);
        });
    }
}

/// The favorite/location shortcuts shown at the top of the sidebar. Each is
/// slug names both the cache key (`fav:<slug>`) and the
/// pack override file (`<slug>.png`). The real path is resolved by [`fav_path`].
pub(crate) const SIDEBAR_FAVORITES: &[&str] = &[
    "applications", "desktop", "documents", "downloads", "pictures", "music", "movies",
];

/// The path a favorite/location slug points at (used for navigation and to fetch
/// the real macOS special-folder icon when no pack overrides it).
pub(crate) fn fav_path(slug: &str) -> PathBuf {
    let home = home_dir();
    match slug {
        "applications" => PathBuf::from("/Applications"),
        "computer" => PathBuf::from("/"),
        "home" => home,
        "desktop" => home.join("Desktop"),
        "documents" => home.join("Documents"),
        "downloads" => home.join("Downloads"),
        "pictures" => home.join("Pictures"),
        "music" => home.join("Music"),
        "movies" => home.join("Movies"),
        other => home.join(other),
    }
}

pub(crate) fn fav_key(slug: &str) -> String {
    format!("fav:{slug}")
}

/// Build the special sidebar icons (Applications, Documents, the Mac, home, …)
/// synchronously. There are only a handful and each is a few ms, so this is fine
/// at startup and on icon-pack changes. A pack override (`<slug>.png`) wins;
/// otherwise we use the real macOS special-folder icon for that path.
pub(crate) fn ensure_sidebar_icons() {
    let mut slugs: Vec<&str> = SIDEBAR_FAVORITES.to_vec();
    slugs.push("home");
    slugs.push("computer");
    for slug in slugs {
        let key = fav_key(slug);
        if ICON_CACHE.with(|c| c.borrow().contains_key(&key)) {
            continue;
        }
        let icon = pack_icon_path(&key)
            .and_then(|p| decode_image_file(&p))
            .or_else(|| build_macos_icon(&fav_path(slug)));
        ICON_CACHE.with(|c| {
            c.borrow_mut().insert(key, icon);
        });
    }
}

/// Snapshot of the sidebar's cloud + volume scans, refreshed off-thread.
static SIDEBAR_SCAN: OnceLock<Mutex<Option<SidebarScan>>> = OnceLock::new();
static SIDEBAR_SCANNING: AtomicBool = AtomicBool::new(false);
type SidebarScan = (Instant, Vec<(String, PathBuf)>, Vec<(String, PathBuf)>);

/// The sidebar's cloud providers + mounted volumes, from a short-lived cache.
/// `render` calls this every frame; the actual `read_dir`/`stat` walk (which
/// can block for seconds on a stale network mount) runs at most every couple of
/// seconds, on a background thread. The very first call scans synchronously so
/// the sidebar is complete on first paint.
pub(crate) fn sidebar_locations() -> (Vec<(String, PathBuf)>, Vec<(String, PathBuf)>) {
    const TTL: Duration = Duration::from_secs(2);
    let cell = SIDEBAR_SCAN.get_or_init(|| Mutex::new(None));
    let cached = cell.lock().unwrap().clone();
    match cached {
        Some((at, cloud, vols)) => {
            if at.elapsed() > TTL && !SIDEBAR_SCANNING.swap(true, Ordering::SeqCst) {
                std::thread::spawn(|| {
                    let fresh = (Instant::now(), cloud_locations(), mounted_volumes());
                    *SIDEBAR_SCAN.get().unwrap().lock().unwrap() = Some(fresh);
                    SIDEBAR_SCANNING.store(false, Ordering::SeqCst);
                });
            }
            (cloud, vols)
        }
        None => {
            let cloud = cloud_locations();
            let vols = mounted_volumes();
            *cell.lock().unwrap() = Some((Instant::now(), cloud.clone(), vols.clone()));
            (cloud, vols)
        }
    }
}

/// Rescan cloud locations and volumes and store them for the sidebar. Blocking
/// (a stale network mount can stall it), so call it off the main thread.
pub(crate) fn rescan_sidebar_now() {
    let fresh = (Instant::now(), cloud_locations(), mounted_volumes());
    *SIDEBAR_SCAN.get_or_init(|| Mutex::new(None)).lock().unwrap() = Some(fresh);
}

/// Cloud-storage locations macOS syncs to disk: iCloud Drive plus every
/// provider under `~/Library/CloudStorage` (Dropbox, Google Drive, OneDrive,
/// Box, …), and a legacy `~/Dropbox` if present. Returns `(label, path)`.
fn cloud_locations() -> Vec<(String, PathBuf)> {
    let home = home_dir();
    let mut out: Vec<(String, PathBuf)> = Vec::new();

    let icloud = home.join("Library/Mobile Documents/com~apple~CloudDocs");
    if icloud.is_dir() {
        out.push(("iCloud Drive".to_string(), icloud));
    }

    let cs = home.join("Library/CloudStorage");
    if let Ok(rd) = fs::read_dir(&cs) {
        let mut providers: Vec<(String, PathBuf)> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .map(|p| {
                let raw = p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                (pretty_cloud_name(&raw), p)
            })
            .collect();
        providers.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
        out.extend(providers);
    }

    // Legacy Dropbox install (pre-CloudStorage) at ~/Dropbox.
    let legacy_dropbox = home.join("Dropbox");
    if legacy_dropbox.is_dir() && !out.iter().any(|(l, _)| l == "Dropbox") {
        out.push(("Dropbox".to_string(), legacy_dropbox));
    }

    out
}

/// Turn a raw CloudStorage folder name ("GoogleDrive-me@x.com", "OneDrive-Personal")
/// into a friendly label ("Google Drive", "OneDrive").
fn pretty_cloud_name(raw: &str) -> String {
    let base = raw.split('-').next().unwrap_or(raw).trim();
    match base {
        "GoogleDrive" => "Google Drive".to_string(),
        "" => raw.to_string(),
        other => other.to_string(),
    }
}

/// Mounted volumes under `/Volumes` (external drives + network shares),
/// excluding the boot volume. Returns `(label, path)`.
fn mounted_volumes() -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    // Mount points flagged `nobrowse` (installer DMGs, simulator runtimes, …)
    // are hidden from Finder's sidebar; hide them here too.
    let hidden = nobrowse_mounts();
    if let Ok(rd) = fs::read_dir("/Volumes") {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_dir() {
                continue;
            }
            // Skip the boot volume (a /Volumes entry that resolves to "/").
            if fs::canonicalize(&p).map(|t| t == Path::new("/")).unwrap_or(false) {
                continue;
            }
            // Skip nobrowse mounts (and their resolved targets).
            let resolved = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
            if hidden.contains(&p) || hidden.contains(&resolved) {
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            out.push((name, p));
        }
    }
    out.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    out
}

/// The set of currently-mounted paths flagged `nobrowse` (per `mount`), which
/// macOS hides from Finder — mounted installer disk images, OS simulator
/// runtimes, cryptex mounts, and the like.
fn nobrowse_mounts() -> HashSet<PathBuf> {
    let mut set = HashSet::new();
    if let Ok(out) = Command::new("/sbin/mount").output() {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                // Format: "<dev> on <mount point> (<fstype>, <flags…>)".
                let Some(on) = line.find(" on ") else { continue };
                let rest = &line[on + 4..];
                let Some(paren) = rest.rfind(" (") else { continue };
                let mount_point = &rest[..paren];
                let flags = &rest[paren + 2..];
                if flags.contains("nobrowse") {
                    set.insert(PathBuf::from(mount_point));
                }
            }
        }
    }
    set
}

/// Paths whose real macOS icon should be cached for the sidebar (cloud
/// providers + mounted volumes). These are dynamic, so their icons are keyed by
/// the path string and (re)built by [`ensure_dynamic_sidebar_icons`].
fn dynamic_sidebar_paths() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = cloud_locations().into_iter().map(|(_, p)| p).collect();
    v.extend(mounted_volumes().into_iter().map(|(_, p)| p));
    v
}

/// Build the real macOS icons for the currently-mounted volumes and synced
/// cloud folders, keyed by path. Cheap (icon_tiff is a few ms) and main-thread,
/// so it's safe to call on navigation / startup — never from render.
pub(crate) fn ensure_dynamic_sidebar_icons() {
    for p in dynamic_sidebar_paths() {
        let key = p.to_string_lossy().into_owned();
        if ICON_CACHE.with(|c| c.borrow().contains_key(&key)) {
            continue;
        }
        let icon = build_macos_icon(&p);
        ICON_CACHE.with(|c| {
            c.borrow_mut().insert(key, icon);
        });
    }
}

// ----- native OS file drag-out (drag files into Finder / other apps) ---------

define_class!(
    // A minimal NSDraggingSource: it only needs to say the drag is a "copy".
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "FolioDragSource"]
    struct DragSource;

    unsafe impl NSObjectProtocol for DragSource {}

    unsafe impl NSDraggingSource for DragSource {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn source_operation_mask(
            &self,
            _session: &NSDraggingSession,
            _context: NSDraggingContext,
        ) -> NSDragOperation {
            // Copy only: dragging out to another app never moves/deletes the
            // original file.
            NSDragOperation::Copy
        }

        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn ended(&self, _session: &NSDraggingSession, _point: objc2_foundation::NSPoint, _op: NSDragOperation) {
            end_gpui_drag();
        }
    }
);

thread_local! {
    /// The GPUI view that started the current native drag.
    static DRAG_VIEW: RefCell<Option<objc2::rc::Retained<objc2_app_kit::NSView>>> = const { RefCell::new(None) };
}

/// The native drag session swallows the mouse-up, so gpui never learns the
/// button was released: its macOS backend keeps replaying the last
/// pressed-button move every 16 ms, which drags hover (and the marquee) back to
/// where the drag began (#30). Hand gpui's view the missing mouse-up, far
/// outside the window so it can't complete a click on any row.
fn end_gpui_drag() {
    use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSEventType};
    let Some(view) = DRAG_VIEW.with(|v| v.borrow_mut().take()) else { return };
    let Some(window) = view.window() else { return };
    let up = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        NSEventType::LeftMouseUp,
        objc2_foundation::NSPoint::new(-100_000.0, -100_000.0),
        NSEventModifierFlags::empty(),
        objc2_foundation::NSProcessInfo::processInfo().systemUptime(),
        window.windowNumber(),
        None,
        0,
        1,
        0.0,
    );
    if let Some(up) = up {
        unsafe {
            let _: () = objc2::msg_send![&*view, mouseUp: &*up];
        }
    }
}

thread_local! {
    /// One shared dragging-source instance, reused for every drag.
    static DRAG_SOURCE: RefCell<Option<objc2::rc::Retained<DragSource>>> = RefCell::new(None);
}

fn drag_source(mtm: objc2::MainThreadMarker) -> objc2::rc::Retained<DragSource> {
    DRAG_SOURCE.with(|c| {
        c.borrow_mut()
            .get_or_insert_with(|| unsafe { objc2::msg_send![DragSource::alloc(mtm), init] })
            .clone()
    })
}

/// The GPUI content `NSView` pointer for this window (for native drag sessions).
pub(crate) fn ns_view_ptr(window: &Window) -> Option<*mut std::ffi::c_void> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::AppKit(h) => Some(h.ns_view.as_ptr()),
        _ => None,
    }
}

thread_local! {
    /// Each pane's width as of the last paint (0 = not yet measured).
    pub(crate) static PANE_W: RefCell<[f32; 2]> = const { RefCell::new([0.0; 2]) };
}

pub(crate) fn pane_width(pane: usize) -> f32 {
    PANE_W.with(|w| w.borrow()[pane.min(1)])
}

thread_local! {
    /// The open share picker, kept alive while its popover is showing.
    static SHARE_PICKER: RefCell<Option<objc2::rc::Retained<objc2_app_kit::NSSharingServicePicker>>> =
        const { RefCell::new(None) };
}

/// Show macOS's share popover (AirDrop, Messages, Mail, Notes, share
/// extensions…) for `paths`, pointing at `at` (window coords, top-left origin).
/// Picking a service runs it; the system handles everything from there.
pub(crate) fn show_share_picker(view_ptr: *mut std::ffi::c_void, at: (f32, f32), paths: &[PathBuf]) {
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_app_kit::{NSSharingServicePicker, NSView};
    use objc2_foundation::{NSArray, NSPoint, NSRect, NSRectEdge, NSSize};

    if paths.is_empty() || view_ptr.is_null() || objc2::MainThreadMarker::new().is_none() {
        return;
    }
    // SAFETY: the GPUI content view is a live NSView on the main thread.
    let view: &NSView = unsafe { &*(view_ptr as *const NSView) };
    let urls: Vec<Retained<AnyObject>> = paths
        .iter()
        .filter_map(|p| p.to_str())
        .map(|s| Retained::into_super(Retained::into_super(NSURL::fileURLWithPath(&NSString::from_str(s)))))
        .collect();
    if urls.is_empty() {
        return;
    }
    let items = NSArray::from_retained_slice(&urls);
    // SAFETY: file NSURLs conform to NSPasteboardWriting, as the picker requires.
    let picker = unsafe { NSSharingServicePicker::initWithItems(NSSharingServicePicker::alloc(), &items) };
    let (x, y) = (at.0 as f64, at.1 as f64);
    let y = if view.isFlipped() { y } else { view.bounds().size.height - y };
    let rect = NSRect { origin: NSPoint { x, y }, size: NSSize { width: 1.0, height: 1.0 } };
    picker.showRelativeToRect_ofView_preferredEdge(rect, view, NSRectEdge::MinY);
    SHARE_PICKER.with(|p| *p.borrow_mut() = Some(picker));
}

/// Start a native macOS drag session carrying `paths` as file URLs. macOS then
/// drives the drag through the normal run loop; dropping on another app copies
/// the files there, and dropping back on Folio arrives as an external-file
/// drop (handled by our `ExternalPaths` drop targets).
pub(crate) fn start_os_file_drag(view_ptr: *mut std::ffi::c_void, paths: &[PathBuf]) {
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, ProtocolObject};
    use objc2::AllocAnyThread;
    use objc2_app_kit::{
        NSApplication, NSDraggingItem, NSDraggingSource, NSPasteboardWriting, NSView, NSWorkspace,
    };
    use objc2_foundation::{NSArray, NSPoint, NSRect, NSSize, NSString, NSURL};

    if paths.is_empty() || view_ptr.is_null() {
        return;
    }
    let Some(mtm) = objc2::MainThreadMarker::new() else {
        return;
    };
    // SAFETY: the GPUI content view is a live NSView on the main thread.
    let view: &NSView = unsafe { &*(view_ptr as *const NSView) };
    let app = NSApplication::sharedApplication(mtm);
    let Some(event) = app.currentEvent() else {
        return;
    };
    let base = event.locationInWindow();
    let workspace = NSWorkspace::sharedWorkspace();

    let mut items: Vec<Retained<NSDraggingItem>> = Vec::new();
    for (i, p) in paths.iter().enumerate() {
        let Some(s) = p.to_str() else { continue };
        let ns = NSString::from_str(s);
        let url = NSURL::fileURLWithPath(&ns);
        let writer: &ProtocolObject<dyn NSPasteboardWriting> = ProtocolObject::from_ref(&*url);
        let item = NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), writer);

        let icon = workspace.iconForFile(&ns);
        let size = NSSize { width: 48.0, height: 48.0 };
        icon.setSize(size);
        // Fan the icons out slightly so a multi-file drag reads as a stack.
        let off = i as f64 * 6.0;
        let frame = NSRect {
            origin: NSPoint { x: base.x - 24.0 + off, y: base.y - 24.0 - off },
            size,
        };
        let contents: &AnyObject = &icon;
        unsafe { item.setDraggingFrame_contents(frame, Some(contents)) };
        items.push(item);
    }
    if items.is_empty() {
        return;
    }
    let array = NSArray::from_retained_slice(&items);

    let source = drag_source(mtm);
    let source_proto: &ProtocolObject<dyn NSDraggingSource> = ProtocolObject::from_ref(&*source);
    DRAG_VIEW.with(|v| *v.borrow_mut() = Some(objc2::Message::retain(view)));
    let _ = view.beginDraggingSessionWithItems_event_source(&array, &event, source_proto);
}

/// A sidebar icon element by cache key, falling back to the generic folder icon
/// so a row is never blank.
pub(crate) fn sidebar_icon(key: &str, size: f32) -> AnyElement {
    let handle = lookup_cached(key).or_else(|| lookup_cached(FOLDER_KEY));
    if let Some(handle) = handle {
        return img(ImageSource::Render(handle))
            .w(px(size))
            .h(px(size))
            .into_any_element();
    }
    div().child("📁").into_any_element()
}

/// Ask NSWorkspace for `path`'s icon, decode it, and convert to a GPUI image.
/// This is the expensive part (AppKit + TIFF decode + resize), so it runs only
/// off the render path, in the background pre-warm task.
/// Fetch a file's macOS icon as TIFF bytes, rendered at a small fixed size.
///
/// `iconForFile` is instant, but `NSImage::TIFFRepresentation` renders *every*
/// representation up to 1024px (tens to hundreds of ms). Instead we draw the
/// icon once into a 128px bitmap and serialize only that — a few ms. Touches
/// AppKit, so it must run on the main thread.
pub(crate) fn icon_tiff(path: &Path) -> Option<Vec<u8>> {
    use objc2_foundation::{NSPoint, NSRect, NSSize};

    let path_str = path.to_str()?;
    let workspace = NSWorkspace::sharedWorkspace();
    let ns_path = NSString::from_str(path_str);
    let image: objc2::rc::Retained<NSImage> = workspace.iconForFile(&ns_path);

    let rep = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            128,
            128,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            0,
            0,
        )
    }?;
    let ctx = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep)?;
    NSGraphicsContext::saveGraphicsState_class();
    NSGraphicsContext::setCurrentContext(Some(&ctx));
    let dst = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(128.0, 128.0));
    let zero = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(0.0, 0.0));
    image.drawInRect_fromRect_operation_fraction(dst, zero, NSCompositingOperation::Copy, 1.0);
    NSGraphicsContext::restoreGraphicsState_class();

    let data: objc2::rc::Retained<NSData> = rep.TIFFRepresentation()?;
    if data.len() == 0 {
        return None;
    }
    Some(data.to_vec())
}

/// Decode TIFF icon bytes and convert to a 128px GPUI image. Pure CPU (the
/// expensive part — the large TIFF decode), safe to run off the main thread.
pub(crate) fn decode_icon(tiff: &[u8]) -> Option<Arc<RenderImage>> {
    let decoded = image::load_from_memory(tiff).ok()?;
    // 128px stays crisp in the Icons/Gallery views; the GPU downscales cleanly
    // to 16px in list view. One cached icon per file type.
    let decoded = decoded.resize_exact(128, 128, image::imageops::FilterType::Lanczos3);
    let rgba = decoded.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut raw = rgba.into_raw();
    // RenderImage expects BGRA; the decoded buffer is RGBA, so swap R and B.
    for px in raw.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    let buffer = image::RgbaImage::from_raw(w, h, raw)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

/// Build a file's icon synchronously (AppKit fetch + decode). Used only at
/// startup for the base folder/file icons; the per-type prewarm splits these
/// across threads to keep navigation smooth.
fn build_macos_icon(path: &Path) -> Option<Arc<RenderImage>> {
    let tiff = icon_tiff(path)?;
    decode_icon(&tiff)
}
