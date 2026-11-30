use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, BufReader};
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

#[cfg(not(test))]
const SHARED_FILE_LIST: &str = "Library/Application Support/com.apple.sharedfilelist";
static FULL_DISK_ACCESS: OnceLock<AtomicBool> = OnceLock::new();

#[cfg(test)]
fn probe_full_disk_access() -> bool {
    true
}

#[cfg(not(test))]
fn probe_full_disk_access() -> bool {
    fs::read_dir(home_dir().join(SHARED_FILE_LIST)).is_ok()
}

pub(crate) fn has_full_disk_access() -> bool {
    FULL_DISK_ACCESS.get_or_init(|| AtomicBool::new(probe_full_disk_access())).load(Ordering::Relaxed)
}

pub(crate) fn refresh_full_disk_access() -> bool {
    let granted = probe_full_disk_access();
    FULL_DISK_ACCESS.get_or_init(|| AtomicBool::new(granted)).store(granted, Ordering::Relaxed);
    granted
}

pub(crate) fn open_full_disk_access_settings(cx: &mut gpui::App) {
    cx.open_url("x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles");
}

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
    let status = wait_for_child(&mut child, limit).map_err(|e| {
        if e.kind() == io::ErrorKind::TimedOut { "timed out talking to the cloud provider".into() } else { e.to_string() }
    })?;
    let err = reader.join().unwrap_or_default();
    if status.success() { Ok(()) } else { Err(err.trim().lines().last().unwrap_or("failed").to_string()) }
}

fn wait_for_child(child: &mut std::process::Child, limit: Duration) -> io::Result<std::process::ExitStatus> {
    let start = Instant::now();
    let error = loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if start.elapsed() >= limit => break io::ErrorKind::TimedOut.into(),
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => break e,
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    Err(error)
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

pub(crate) fn icloud_drive_root() -> PathBuf {
    home_dir().join("Library/Mobile Documents/com~apple~CloudDocs")
}

pub(crate) fn is_icloud_drive_root(dir: &Path) -> bool {
    let root = icloud_drive_root();
    dir == root || fs::canonicalize(dir).is_ok_and(|resolved| {
        resolved == root || (has_full_disk_access() && fs::canonicalize(root).is_ok_and(|r| resolved == r))
    })
}

pub(crate) fn icloud_container_for_docs(path: &Path) -> Option<PathBuf> {
    let container = path.parent()?;
    (path.ends_with("Documents") && container.parent()?.ends_with("Mobile Documents")
        && !container.ends_with("com~apple~CloudDocs")).then(|| container.to_owned())
}

pub(crate) fn localized_display_name(path: &Path) -> Option<String> {
    let path = path.to_str()?;
    Some(objc2::rc::autoreleasepool(|_| {
        let manager = objc2_foundation::NSFileManager::defaultManager();
        manager.displayNameAtPath(&NSString::from_str(path)).to_string()
    }))
}

pub(crate) fn icloud_container_display_name(container: &Path) -> Option<String> {
    if let Some(name) = localized_display_name(container).filter(|n| !n.is_empty() && !n.contains('~')) {
        return Some(name);
    }
    let raw = container.file_name()?.to_str()?;
    if raw.starts_with("com~apple~") {
        return None;
    }
    raw.rsplit('~').find(|s| !s.is_empty()).map(str::to_owned)
}

pub(crate) fn icloud_app_containers_in(mobile_docs_dir: &Path, with_metadata: bool) -> Vec<crate::model::Entry> {
    use std::os::macos::fs::MetadataExt;

    let Ok(children) = fs::read_dir(mobile_docs_dir) else { return Vec::new() };
    children.flatten().filter_map(|child| {
        let raw = child.file_name();
        if raw.as_encoded_bytes().starts_with(b".") || raw == "com~apple~CloudDocs" {
            return None;
        }
        let visible_dir = |md: &fs::Metadata| md.is_dir() && md.st_flags() & libc::UF_HIDDEN == 0;
        if !visible_dir(&child.metadata().ok()?) {
            return None;
        }
        let container = child.path();
        let docs = container.join("Documents");
        let metadata = fs::metadata(&docs).ok()?;
        if !visible_dir(&metadata) {
            return None;
        }
        Some(crate::model::Entry {
            name: icloud_container_display_name(&container)?,
            is_dir: true,
            size: 0,
            modified: with_metadata.then(|| metadata.modified().ok()).flatten(),
            created: with_metadata.then(|| metadata.created().ok()).flatten(),
            loaded: with_metadata,
            target: Some(docs),
        })
    }).collect()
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

/// A File Provider can return an empty POSIX directory until a coordinated
/// reader asks for its children. Keep the caller's wait bounded even if the
/// provider stops responding inside the synchronous Foundation callback.
#[cfg(not(test))]
pub(crate) fn enumerate_cloud_dir_coordinated(dir: &Path) -> std::io::Result<Vec<OsString>> {
    use std::io::{Error, ErrorKind};
    use std::ptr::NonNull;
    use objc2_foundation::{NSError, NSFileCoordinator, NSFileManager};

    fn io_error(error: &NSError) -> Error {
        let domain = error.domain().to_string();
        if domain == "NSPOSIXErrorDomain" {
            return Error::from_raw_os_error(error.code() as i32);
        }
        let kind = if domain == "NSCocoaErrorDomain" && error.code() == objc2_foundation::NSFileReadNoPermissionError {
            ErrorKind::PermissionDenied
        } else {
            ErrorKind::Other
        };
        Error::new(kind, error.localizedDescription().to_string())
    }

    fn children(url: &NSURL) -> std::io::Result<Vec<OsString>> {
        use objc2::rc::Retained;
        use objc2_foundation::{NSArray, NSDirectoryEnumerationOptions};

        let manager = NSFileManager::defaultManager();
        let urls: Result<Retained<NSArray<NSURL>>, Retained<NSError>> = unsafe {
            objc2::msg_send![&*manager, contentsOfDirectoryAtURL: url,
                includingPropertiesForKeys: None::<&NSArray<NSString>>,
                options: NSDirectoryEnumerationOptions::empty(), error: _]
        };
        Ok(urls.map_err(|e| io_error(&e))?.iter().filter_map(|url| {
            Some(url.to_file_path()?.file_name()?.to_owned())
        }).collect())
    }

    let (send, recv) = std::sync::mpsc::sync_channel(1);
    let dir = dir.to_owned();
    std::thread::spawn(move || objc2::rc::autoreleasepool(|_| {
        let read = || {
            let url = NSURL::from_directory_path(&dir).ok_or(ErrorKind::InvalidInput)?;
            let coordinator = NSFileCoordinator::initWithFilePresenter(NSFileCoordinator::alloc(), None);
            let result = RefCell::new(Err(ErrorKind::Other.into()));
            let accessor = block2::StackBlock::new(|url: NonNull<NSURL>| {
                *result.borrow_mut() = children(unsafe { url.as_ref() });
            });
            let mut error: Option<objc2::rc::Retained<NSError>> = None;
            // Foundation calls the non-escaping accessor synchronously with
            // the coordinated URL, which can differ from the requested URL.
            unsafe {
                let _: () = objc2::msg_send![&*coordinator, coordinateReadingItemAtURL: &*url,
                    options: objc2_foundation::NSFileCoordinatorReadingOptions::empty(),
                    error: Some(&mut error), byAccessor: &*accessor];
            }
            match error {
                None => result.into_inner(),
                // If the coordination service itself is unavailable, the
                // provider can still supply children directly to NSFileManager.
                Some(error) => match children(&url) {
                    Ok(names) if !names.is_empty() => Ok(names),
                    Err(e) if e.kind() == ErrorKind::PermissionDenied => Err(e),
                    _ => Err(io_error(&error)),
                },
            }
        };
        let _ = send.send(read());
    }));
    recv.recv_timeout(Duration::from_secs(8)).map_err(|e| match e {
        std::sync::mpsc::RecvTimeoutError::Timeout => Error::from(ErrorKind::TimedOut),
        std::sync::mpsc::RecvTimeoutError::Disconnected => Error::from(ErrorKind::BrokenPipe),
    })?
}

#[cfg(test)]
pub(crate) fn enumerate_cloud_dir_coordinated(dir: &Path) -> std::io::Result<Vec<OsString>> {
    fs::read_dir(dir)?.map(|e| e.map(|child| child.file_name())).collect()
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
    // Cache-only lookup. Use the generic icon until the app folder or file type is warm.
    let handle = if is_dir {
        lookup_dir_icon(path).or_else(|| lookup_cached(FOLDER_KEY))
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

pub(crate) fn dir_icon_key(path: &Path) -> String {
    format!("\0dir:{}", path.display())
}

pub(crate) fn lookup_dir_icon(path: &Path) -> Option<Arc<RenderImage>> {
    lookup_cached(&dir_icon_key(path))
}

pub(crate) fn has_dir_icon_cached(path: &Path) -> bool {
    ICON_CACHE.with(|cache| cache.borrow().contains_key(&dir_icon_key(path)))
}

pub(crate) fn store_dir_icon(path: &Path, icon: Option<Arc<RenderImage>>) {
    ICON_CACHE.with(|cache| cache.borrow_mut().insert(dir_icon_key(path), icon));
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
        "recents" => PathBuf::from(FINDER_RECENTS_PATH),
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

#[derive(Clone, PartialEq)]
pub(crate) struct SidebarFavorite {
    pub(crate) slug: Option<&'static str>,
    pub(crate) label: String,
    pub(crate) icon_key: String,
    pub(crate) path: PathBuf,
}

fn fav_custom_key(path: &Path) -> String {
    format!("fav-path:{}", path.display())
}

fn sidebar_favorite(path: PathBuf) -> SidebarFavorite {
    let slug = SIDEBAR_FAVORITES.iter().copied().chain(["home", "recents"]).find(|s| fav_path(s) == path);
    SidebarFavorite {
        slug,
        icon_key: slug.map(fav_key).unwrap_or_else(|| fav_custom_key(&path)),
        label: crate::model::path_label(&path),
        path,
    }
}

pub(crate) const FINDER_RECENTS_PATH: &str =
    "/System/Library/CoreServices/Finder.app/Contents/Resources/MyLibraries/myDocuments.cannedSearch";

pub(crate) fn is_finder_recents(path: &Path) -> bool {
    path == Path::new(FINDER_RECENTS_PATH)
}

pub(crate) fn is_finder_virtual_favorite(path: &Path) -> bool {
    if is_finder_recents(path) { return false; }
    path.starts_with("/System/Library/CoreServices/Finder.app")
        || path.extension().is_some_and(|ext| {
            ext.eq_ignore_ascii_case("cannedsearch") || ext.eq_ignore_ascii_case("savedsearch")
        })
}

fn plist_document(data: &[u8]) -> Option<objc2::rc::Retained<objc2_foundation::NSXMLDocument>> {
    use objc2::rc::Retained;
    use objc2_foundation::{NSPropertyListFormat, NSPropertyListSerialization};

    let bytes = NSData::with_bytes(data);
    // Match the Foundation selector's declared object, options, and out types.
    let plist: Result<Retained<objc2::runtime::AnyObject>, Retained<objc2_foundation::NSError>> = unsafe {
        objc2::msg_send![objc2::class!(NSPropertyListSerialization), propertyListWithData: &*bytes,
            options: objc2_foundation::NSPropertyListMutabilityOptions::Immutable,
            format: std::ptr::null_mut::<NSPropertyListFormat>(), error: _]
    };
    let plist = plist.ok()?;
    let xml = unsafe {
        NSPropertyListSerialization::dataWithPropertyList_format_options_error(&plist, NSPropertyListFormat::XMLFormat_v1_0, 0)
    }.ok()?;
    crate::xml::document(&xml)
}

pub(crate) fn parse_saved_search_query(data: &[u8]) -> Option<String> {
    use crate::xml::{nodes, value};

    let doc = plist_document(data)?;
    let raw = "key[.='RawQuery']/following-sibling::*[1][self::string]";
    ["/plist/dict", "/plist/dict/key[.='RawQueryDict']/following-sibling::*[1][self::dict]"]
        .iter()
        .find_map(|parent| nodes(&doc, &format!("{parent}/{raw}")).first()
            .map(|node| value(node)).filter(|query| !query.trim().is_empty()))
}

pub(crate) fn finder_recents_query(bundle: &Path) -> String {
    const DEFAULT: &str = r#"(kMDItemLastUsedDate = "*") && ((kMDItemContentTypeTree = public.content) || (kMDItemContentTypeTree = "com.microsoft.*"cdw) || (kMDItemContentTypeTree = public.archive))"#;
    fs::read(bundle.join("Resources/search.savedSearch")).ok()
        .and_then(|data| parse_saved_search_query(&data))
        .unwrap_or_else(|| DEFAULT.to_owned())
}

type RecentItems = Vec<(PathBuf, Option<SystemTime>)>;

pub(crate) fn parse_mdfind_last_used(output: &[u8], home: &Path, show_hidden: bool, limit: usize) -> RecentItems {
    let mut latest = HashMap::new();
    for record in output.split(|&b| b == 0) {
        let Ok(record) = std::str::from_utf8(record) else { continue };
        let Some((name, attr)) = record.rsplit_once("kMDItemLastUsedDate") else { continue };
        let Some(ts) = attr.trim_start().strip_prefix('=') else { continue };
        let Ok(date) = chrono::DateTime::parse_from_str(ts.trim(), "%Y-%m-%d %H:%M:%S %z") else { continue };
        let path = Path::new(name.trim_end());
        let Ok(relative) = path.strip_prefix(home) else { continue };
        if relative.as_os_str().is_empty() || relative.components().any(|c| {
            let part = c.as_os_str();
            part == ".." || part == ".Trash" || (!show_hidden && part.as_encoded_bytes().starts_with(b"."))
        }) {
            continue;
        }
        if relative.starts_with("Library") && !relative.starts_with("Library/Mobile Documents")
            && !relative.starts_with("Library/CloudStorage") {
            continue;
        }
        let last_used = SystemTime::from(date);
        let time = latest.entry(path).or_insert(last_used);
        *time = (*time).max(last_used);
    }
    let mut items: Vec<_> = latest.into_iter().collect();
    items.sort_unstable_by(|(a, ta), (b, tb)| tb.cmp(ta).then_with(|| a.cmp(b)));
    items.into_iter().take(limit).map(|(p, t)| (p.to_owned(), Some(t))).collect()
}

struct CachedRecents {
    generation: u64,
    bundle: PathBuf,
    show_hidden: bool,
    finished: Instant,
    items: io::Result<RecentItems>,
}

static RECENTS_CACHE: Mutex<Option<CachedRecents>> = Mutex::new(None);
// Invalidate from the UI without waiting for a background mdfind.
static RECENTS_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn invalidate_finder_recents_cache() {
    RECENTS_GENERATION.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn query_finder_recents(bundle: &Path) -> io::Result<RecentItems> {
    if cfg!(test) {
        return Ok(Vec::new());
    }
    let show_hidden = crate::fs_listing::SHOW_HIDDEN.load(Ordering::Relaxed);
    let mut cache = RECENTS_CACHE.lock().unwrap();
    let generation = RECENTS_GENERATION.load(Ordering::Relaxed);
    let cached = match cache.as_ref() {
        Some(hit) if hit.bundle == bundle && hit.show_hidden == show_hidden && hit.generation == generation
            && hit.finished.elapsed() < Duration::from_secs(2) => hit,
        _ => {
            let items = spotlight_recents(bundle, show_hidden);
            cache.insert(CachedRecents {
                generation, bundle: bundle.to_owned(), show_hidden, finished: Instant::now(), items,
            })
        }
    };
    cached.items.as_ref().cloned().map_err(|e| io::Error::new(e.kind(), e.to_string()))
}

fn spotlight_recents(bundle: &Path, show_hidden: bool) -> io::Result<RecentItems> {
    use std::io::Read;

    let home = home_dir();
    let mut child = Command::new("/usr/bin/mdfind").args(["-0", "-onlyin"]).arg(&home)
        .args(["-attr", "kMDItemLastUsedDate"]).arg(finder_recents_query(bundle))
        .stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let mut stdout = child.stdout.take().expect("mdfind stdout is piped");
    // Drain concurrently so a full pipe cannot stall mdfind before it exits.
    let reader = std::thread::spawn(move || {
        let mut data = Vec::new();
        stdout.read_to_end(&mut data)?;
        Ok::<_, io::Error>(data)
    });
    let status = wait_for_child(&mut child, Duration::from_secs(10))?;
    if !status.success() {
        return Err(io::Error::other(format!("mdfind exited with {status}")));
    }
    let data = reader.join().map_err(|_| io::Error::other("mdfind reader panicked"))??;
    Ok(parse_mdfind_last_used(&data, &home, show_hidden, 300))
}

pub(crate) fn parse_sfl_favorites_bytes(data: &[u8]) -> Option<Vec<SidebarFavorite>> {
    use objc2::rc::Retained;
    use objc2_foundation::{NSDataBase64DecodingOptions, NSURLBookmarkResolutionOptions, NSXMLNode};
    use crate::xml::{nodes, value};

    type Node = Retained<NSXMLNode>;
    fn field(node: &NSXMLNode, key: &str) -> Option<Node> {
        nodes(node, &format!("key[.='{key}']/following-sibling::*[1]")).pop()
    }
    // XML serialization turns opaque CFKeyedArchiverUIDs into CF$UID dictionaries.
    // Only look up bare integers in reference positions (visibility is a scalar).
    fn resolve(node: Node, objects: &[Node], integer_ref: bool) -> Option<Node> {
        let index: usize = if let Some(uid) = field(&node, "CF$UID") {
            value(&uid).parse().ok()?
        } else if integer_ref && node.name()?.to_string() == "integer" {
            value(&node).parse().ok()?
        } else {
            return Some(node);
        };
        objects.get(index).cloned()
    }
    // NSDictionary is archived as parallel key and value arrays. SFLListItem
    // versions with directly keyed fields also occur in shared file lists.
    fn archived_field(node: &NSXMLNode, key: &str, objects: &[Node]) -> Option<Node> {
        if let Some(value) = field(node, key) { return Some(value); }
        let keys = field(node, "NS.keys")?;
        let values = field(node, "NS.objects")?;
        nodes(&keys, "*").into_iter().zip(nodes(&values, "*")).find_map(|(k, v)| {
            (value(&*resolve(k, objects, true)?) == key).then_some(v)
        })
    }

    let doc = plist_document(data)?;
    let archive = nodes(&doc, "/plist/dict").pop()?;
    let objects = nodes(&*field(&archive, "$objects")?, "*");
    let top = field(&archive, "$top")?;
    let root = resolve(field(&top, "root")?, &objects, true)?;
    let items = resolve(archived_field(&root, "items", &objects)?, &objects, true)?;
    let array = field(&items, "NS.objects").unwrap_or(items);
    let mut seen = HashSet::new();
    let favorites: Vec<_> = nodes(&array, "*").into_iter().filter_map(|node| {
        let item = resolve(node, &objects, true)?;
        if let Some(v) = archived_field(&item, "visibility", &objects) {
            // Bare integer references occur in NS.objects, while directly keyed
            // integer properties are inline values.
            let referenced = field(&item, "visibility").is_none();
            if value(&*resolve(v, &objects, referenced)?).parse::<i64>().ok()? != 0 { return None; }
        }
        let bookmark = archived_field(&item, "Bookmark", &objects)
            .or_else(|| archived_field(&item, "bookmark", &objects))?;
        let encoded = resolve(bookmark, &objects, true)?;
        let data = match field(&encoded, "NS.data") {
            Some(data) => resolve(data, &objects, true)?,
            None => encoded,
        };
        if data.name()?.to_string() != "data" { return None; }
        let bookmark = NSData::initWithBase64EncodedString_options(
            NSData::alloc(), &*data.stringValue()?, NSDataBase64DecodingOptions::IgnoreUnknownCharacters,
        )?;
        let opts = NSURLBookmarkResolutionOptions::WithoutUI | NSURLBookmarkResolutionOptions::WithoutMounting;
        let mut stale = objc2::runtime::Bool::NO;
        let url = unsafe { NSURL::URLByResolvingBookmarkData_options_relativeToURL_bookmarkDataIsStale_error(
            &bookmark, opts, None, &mut stale,
        ) }.ok()?;
        if !url.isFileURL() { return None; }
        let path = url.to_file_path()?;
        (!is_finder_virtual_favorite(&path) && path.is_dir() && seen.insert(path.clone())).then(|| sidebar_favorite(path))
    }).collect();
    (!favorites.is_empty()).then_some(favorites)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FinderFavoritesStatus {
    Synced,
    PermissionDenied,
    Unavailable,
}

pub(crate) fn finder_favorites_in(dir: &Path) -> Result<Vec<SidebarFavorite>, FinderFavoritesStatus> {
    use std::io::ErrorKind;
    use FinderFavoritesStatus::{PermissionDenied, Unavailable};

    let status = |error: std::io::Error| match error.kind() {
        ErrorKind::PermissionDenied => PermissionDenied,
        _ => Unavailable,
    };
    let mut newest = None;
    for entry in fs::read_dir(dir).map_err(status)? {
        let entry = entry.map_err(status)?;
        let name = entry.file_name();
        let version = match name.to_str().and_then(|s| s.strip_prefix("com.apple.LSSharedFileList.FavoriteItems.sfl")) {
            Some("2") => 2,
            Some("3") => 3,
            Some("4") => 4,
            _ => continue,
        };
        let metadata = match entry.metadata() {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => continue,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(status(e)),
        };
        let candidate = (metadata.modified().map_err(status)?, version, entry.path());
        if newest.as_ref().is_none_or(|current| candidate > *current) {
            newest = Some(candidate);
        }
    }
    let (_, _, file) = newest.ok_or(Unavailable)?;
    let bytes = fs::read(file).map_err(status)?;
    parse_sfl_favorites_bytes(&bytes).ok_or(Unavailable)
}

#[cfg(not(test))]
pub(crate) fn finder_favorites_probe() -> Result<Vec<SidebarFavorite>, FinderFavoritesStatus> {
    if !has_full_disk_access() {
        return Err(FinderFavoritesStatus::PermissionDenied);
    }
    finder_favorites_in(&home_dir().join(SHARED_FILE_LIST))
}

#[cfg(test)]
pub(crate) fn finder_favorites_probe() -> Result<Vec<SidebarFavorite>, FinderFavoritesStatus> {
    Err(FinderFavoritesStatus::Unavailable)
}

struct FavoritesScan {
    at: Instant,
    favorites: Vec<SidebarFavorite>,
    status: FinderFavoritesStatus,
}

impl FavoritesScan {
    fn probe() -> Self {
        let (favorites, status) = match objc2::rc::autoreleasepool(|_| finder_favorites_probe()) {
            Ok(list) => (list, FinderFavoritesStatus::Synced),
            Err(FinderFavoritesStatus::PermissionDenied) => (Vec::new(), FinderFavoritesStatus::PermissionDenied),
            Err(status) => (SIDEBAR_FAVORITES.iter().map(|s| sidebar_favorite(fav_path(s))).collect(), status),
        };
        Self { at: Instant::now(), favorites, status }
    }
}

static FAVORITES_SCAN: OnceLock<Mutex<FavoritesScan>> = OnceLock::new();

pub(crate) fn rescan_favorites_now() {
    if let Some(cache) = FAVORITES_SCAN.get() {
        *cache.lock().unwrap() = FavoritesScan::probe();
    }
}

pub(crate) fn sidebar_favorites() -> Vec<SidebarFavorite> {
    static SCANNING: AtomicBool = AtomicBool::new(false);
    // The first paint sees Finder's order and permission status together.
    let cache = FAVORITES_SCAN.get_or_init(|| Mutex::new(FavoritesScan::probe()));
    let snapshot = cache.lock().unwrap();
    if snapshot.at.elapsed() >= Duration::from_secs(2) && !SCANNING.swap(true, Ordering::AcqRel) {
        std::thread::spawn(|| {
            rescan_favorites_now();
            SCANNING.store(false, Ordering::Release);
        });
    }
    snapshot.favorites.clone()
}

pub(crate) fn finder_favorites_needs_permission() -> bool {
    FAVORITES_SCAN.get().is_some_and(|cache| cache.lock().unwrap().status == FinderFavoritesStatus::PermissionDenied)
}

/// Build the special sidebar icons (Applications, Documents, the Mac, home, …)
/// synchronously. There are only a handful and each is a few ms, so this is fine
/// at startup and on icon-pack changes. A pack override (`<slug>.png`) wins;
/// otherwise we use the real macOS special-folder icon for that path.
pub(crate) fn ensure_sidebar_icons() {
    for slug in SIDEBAR_FAVORITES.iter().copied().chain(["home", "computer", "recents"]) {
        let key = fav_key(slug);
        if ICON_CACHE.with(|c| c.borrow().contains_key(&key)) {
            continue;
        }
        let protected = matches!(slug, "desktop" | "documents" | "downloads" | "pictures" | "music" | "movies");
        let icon = match pack_icon_path(&key).and_then(|p| decode_image_file(&p)) {
            Some(icon) => Some(icon),
            None if protected && !has_full_disk_access() => continue,
            None => build_macos_icon(&fav_path(slug)),
        };
        ICON_CACHE.with(|c| {
            c.borrow_mut().insert(key, icon);
        });
    }
}

/// Snapshot of the sidebar's cloud + volume scans, refreshed off-thread.
static SIDEBAR_SCAN: OnceLock<Mutex<Option<SidebarScan>>> = OnceLock::new();
static SIDEBAR_SCANNING: AtomicBool = AtomicBool::new(false);

#[derive(Clone)]
struct SidebarScan {
    at: Instant,
    cloud: Vec<(String, PathBuf)>,
    cloud_needs_permission: bool,
    volumes: Vec<(String, PathBuf)>,
}

impl SidebarScan {
    fn probe() -> Self {
        let (cloud, cloud_needs_permission) = cloud_locations();
        let volumes = if has_full_disk_access() { mounted_volumes() } else { Vec::new() };
        Self { at: Instant::now(), cloud, cloud_needs_permission, volumes }
    }
}

pub(crate) fn cloud_storage_needs_permission() -> bool {
    SIDEBAR_SCAN.get().is_some_and(|cache| {
        cache.lock().unwrap().as_ref().is_some_and(|scan| scan.cloud_needs_permission)
    })
}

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
        Some(scan) => {
            if scan.at.elapsed() > TTL && !SIDEBAR_SCANNING.swap(true, Ordering::SeqCst) {
                std::thread::spawn(|| {
                    rescan_sidebar_now();
                    SIDEBAR_SCANNING.store(false, Ordering::SeqCst);
                });
            }
            (scan.cloud, scan.volumes)
        }
        None => {
            let scan = SidebarScan::probe();
            *cell.lock().unwrap() = Some(scan.clone());
            (scan.cloud, scan.volumes)
        }
    }
}

/// Rescan cloud locations and volumes and store them for the sidebar. Blocking
/// (a stale network mount can stall it), so call it off the main thread.
pub(crate) fn rescan_sidebar_now() {
    let fresh = SidebarScan::probe();
    *SIDEBAR_SCAN.get_or_init(|| Mutex::new(None)).lock().unwrap() = Some(fresh);
}

/// Cloud-storage locations macOS syncs to disk: iCloud Drive plus every
/// provider under `~/Library/CloudStorage` (Dropbox, Google Drive, OneDrive,
/// Box, …), and a legacy `~/Dropbox` if present.
fn cloud_locations() -> (Vec<(String, PathBuf)>, bool) {
    if !has_full_disk_access() {
        return (Vec::new(), true);
    }
    let home = home_dir();
    cloud_access_probe(
        &icloud_drive_root(),
        &home.join("Library/CloudStorage"),
        &home.join("Dropbox"),
    )
}

/// List readable providers and report whether opening a cloud directory was denied.
pub(crate) fn cloud_access_probe(
    icloud: &Path,
    cloud_storage: &Path,
    legacy_dropbox: &Path,
) -> (Vec<(String, PathBuf)>, bool) {
    let mut needs_permission = false;
    let mut open_dir = |path: &Path| {
        fs::read_dir(path).inspect_err(|err| {
            if err.kind() == std::io::ErrorKind::PermissionDenied {
                needs_permission = true;
            }
        }).ok()
    };
    let mut locations = Vec::new();
    if icloud.is_dir() && open_dir(icloud).is_some() {
        locations.push(("iCloud Drive".to_string(), icloud.to_owned()));
    }
    if let Some(entries) = open_dir(cloud_storage) {
        let mut providers = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && open_dir(&path).is_some() {
                providers.push((pretty_cloud_name(&entry.file_name().to_string_lossy()), path));
            }
        }
        providers.sort_by_key(|(label, _)| label.to_lowercase());
        locations.extend(providers);
    }
    if !locations.iter().any(|(label, _)| label == "Dropbox")
        && legacy_dropbox.is_dir()
        && open_dir(legacy_dropbox).is_some()
    {
        locations.push(("Dropbox".to_string(), legacy_dropbox.to_owned()));
    }
    (locations, needs_permission)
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
    let (cloud, volumes) = sidebar_locations();
    cloud.into_iter().chain(volumes).map(|(_, path)| path).collect()
}

/// Build the real macOS icons for the currently-mounted volumes and synced
/// cloud folders, keyed by path. Cheap (icon_tiff is a few ms) and main-thread,
/// so it's safe to call on navigation / startup — never from render.
pub(crate) fn ensure_dynamic_sidebar_icons() {
    let paths = dynamic_sidebar_paths().into_iter().map(|p| (p.to_string_lossy().into_owned(), p));
    let favorites = sidebar_favorites().into_iter().filter(|f| f.slug.is_none()).map(|f| (f.icon_key, f.path));
    for (key, p) in paths.chain(favorites) {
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
    crate::model::clear_drag_flags();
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
