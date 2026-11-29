//! Folio — a fast, snappy file manager for macOS.
//!
//! Milestone 2: a left sidebar of shortcuts.
//! - Recent: directories visited recently (tracked + persisted, most-recent first).
//! - Bookmarks: user-pinned directories (the "+" pins the current folder).
//! - Favorites: Applications, Pictures, Documents, Downloads.
//! - Locations: Macintosh HD (/) and the current user's home directory.
//! Clicking any item navigates the main listing. The active location is
//! highlighted. State lives in ~/Library/Application Support/Folio/.

mod app;
mod config;
mod fs_listing;
mod fs_ops;
mod i18n;
mod keymap;
mod macos;
mod model;
mod prefs;
mod preview;
mod search;
mod settings;
mod sftp;
mod templates;
mod theme;
mod ui_widgets;
mod xml;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use gpui::{
    actions, App, Application, Bounds, KeyBinding, Menu, MenuItem, prelude::*, px, size,
    TitlebarOptions, WindowBounds, WindowOptions,
};
use objc2_app_kit::NSWorkspace;
use objc2_foundation::NSString;

use crate::app::Folio;
use crate::config::{
    home_dir, load_icon_bg, load_icon_pack, load_keymap, load_last_dir, load_menu_style,
    load_prefs, load_theme, UpdateCheckGlobal,
};
use crate::fs_listing::{read_entries, read_entries_fast, SHOW_HIDDEN};
use crate::fs_ops::is_pdf;
use crate::keymap::{KeymapGlobal, set_active_keymap};
use crate::macos::{
    cloud_kind, discover_script_actions, ensure_base_icons, ensure_scripts_dir, icon_key,
    icon_tiff, is_dataless, script_action_applies,
};
use crate::model::{CloudKind, SF_DATALESS};
use crate::prefs::{PrefsGlobal, set_active_prefs};
use crate::preview::{build_preview, remote_preview_temp, render_pdf_page};
use crate::search::{FileIndex, FilterQuery, Frecency, IndexEntry, VisitLog};
use crate::settings::open_settings;
use crate::sftp::{
    keychain_set_password, load_sftp_servers, parse_sftp_ls, set_active_sftp_servers, sftp_batch,
    sftp_home, sftp_list, sftp_servers, SftpServer, SftpServersGlobal,
};
use crate::theme::{
    IconPackGlobal, MenuStyleGlobal, refresh_dock_icon, set_active_icon_bg, set_active_icon_pack,
    set_active_menu, set_active_theme, ThemeGlobal,
};

pub(crate) const RECENTS_CAP: usize = 12;

// Menu-bar actions. OpenSettings/Quit are app-level; the rest are dispatched to
// the focused explorer window and handled in `Folio::render`'s root.
actions!(folio, [OpenSettings, Quit]);
actions!(
    folio,
    [
        NewTab,
        NewFolder,
        CloseTab,
        MoveToTrash,
        ViewList,
        ViewIcons,
        ViewColumns,
        ViewGallery,
        ToggleSidebar,
        GoBack,
        GoForward,
        GoHome,
        GoApplications,
        GoComputer,
        FocusSearch,
    ]
);

thread_local! {
    /// The main window's view, so the app-level ⌘, can open Settings in it.
    static MAIN_VIEW: RefCell<Option<gpui::WeakEntity<Folio>>> = const { RefCell::new(None) };
}

pub(crate) fn refresh_app_menus(cx: &mut App) {
    let strings = i18n::s();
    cx.set_menus(vec![
        Menu {
            name: strings.folio.into(),
            items: vec![
                MenuItem::action(strings.settings_menu, OpenSettings),
                MenuItem::separator(),
                MenuItem::action(strings.quit_folio, Quit),
            ],
        },
        Menu {
            name: strings.file_menu.into(),
            items: vec![
                MenuItem::action(strings.new_tab, NewTab),
                MenuItem::action(strings.new_folder, NewFolder),
                MenuItem::separator(),
                MenuItem::action(strings.close_tab, CloseTab),
                MenuItem::action(strings.move_to_trash, MoveToTrash),
            ],
        },
        Menu {
            name: strings.view_menu.into(),
            items: vec![
                MenuItem::action(strings.as_list, ViewList),
                MenuItem::action(strings.as_icons, ViewIcons),
                MenuItem::action(strings.as_columns, ViewColumns),
                MenuItem::action(strings.as_gallery, ViewGallery),
                MenuItem::separator(),
                MenuItem::action(strings.toggle_sidebar, ToggleSidebar),
                MenuItem::action(strings.search_menu, FocusSearch),
            ],
        },
        Menu {
            name: strings.go_menu.into(),
            items: vec![
                MenuItem::action(strings.back, GoBack),
                MenuItem::action(strings.forward, GoForward),
                MenuItem::separator(),
                MenuItem::action(strings.home, GoHome),
                MenuItem::action(strings.applications, GoApplications),
                MenuItem::action(strings.computer, GoComputer),
            ],
        },
    ]);
}

fn main() {
    // Hidden benchmark mode: `folio --index-bench <query>` builds the ~/ index
    // and runs a search, printing timings and the top hits, then exits.
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 3 && args[1] == "--index-bench" {
        let t0 = std::time::Instant::now();
        let index = FileIndex::build(home_dir());
        eprintln!(
            "index: {} entries built in {} ms",
            index.entries.len(),
            t0.elapsed().as_millis()
        );
        let t1 = std::time::Instant::now();
        let hits = index.search(&args[2], 10, &VisitLog::load().frecency(&home_dir()));
        eprintln!(
            "search {:?}: {} hits in {} µs{}",
            args[2],
            hits.len(),
            t1.elapsed().as_micros(),
            if index.partial { " (partial index)" } else { "" }
        );
        for hit in hits {
            eprintln!(
                "  {} {:<28} {}",
                if hit.is_dir { "DIR " } else { "file" },
                hit.name,
                hit.path.display()
            );
        }
        return;
    }
    // Hidden check: `folio --pdf-bench <file> [page]` renders one PDF page
    // through the inspector-pager pipeline and prints the result, then exits.
    if args.len() >= 3 && args[1] == "--pdf-bench" {
        let path = PathBuf::from(&args[2]);
        let page: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(0);
        let t0 = std::time::Instant::now();
        match render_pdf_page(&path, page) {
            Some((_, count)) => eprintln!(
                "ok: rendered page {} of {} in {} ms",
                page + 1,
                count,
                t0.elapsed().as_millis()
            ),
            None => eprintln!("failed to render {}", path.display()),
        }
        return;
    }

    // Scaffold + discover script actions, and test matching/execution.
    // Parse a canned sftp `ls -l` block (arg 2 = file), or live-list a server.
    if args.len() >= 2 && args[1] == "--sftp-parse-test" {
        let sample = "drwxr-xr-x    5 1000     1000         4096 Jul 30 10:00 my folder\n\
                      -rw-r--r--    1 1000     1000       123456 Jul 29 09:00 report.pdf\n\
                      lrwxrwxrwx    1 1000     1000           11 Jan  1  2025 link -> target.txt\n\
                      drwxr-xr-x    2 1000     1000         4096 Jul 30 10:00 .\n\
                      drwxr-xr-x    9 1000     1000         4096 Jul 30 10:00 ..\n\
                      sftp> ls -la /home/user";
        for e in parse_sftp_ls(sample) {
            eprintln!("  {:<14} dir={} size={}", e.name, e.is_dir, e.size);
        }
        return;
    }
    if args.len() >= 3 && args[1] == "--sftp-list" {
        // --sftp-list <[user@]host[:port]> [path] [password]
        let raw = args[2].clone();
        let (user, hostport) = raw.split_once('@').map_or(("", raw.as_str()), |(u, h)| (u, h));
        let (host, port) = hostport
            .rsplit_once(':')
            .filter(|(_, p)| p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty())
            .map(|(h, p)| (h.to_string(), p.parse().unwrap_or(0)))
            .unwrap_or((hostport.to_string(), 0));
        let password = args.get(4).cloned();
        let srv = SftpServer {
            name: host.clone(),
            host,
            user: user.to_string(),
            port,
            key: String::new(),
            use_password: password.is_some(),
            auto_reopen: false,
        };
        if let Some(pw) = &password {
            keychain_set_password(&srv, pw);
            eprintln!("(password mode: stored in Keychain, using expect+ControlMaster)");
        }
        let path = args.get(3).cloned().unwrap_or_else(|| ".".into());
        match sftp_home(&srv, true) {
            Ok(h) => eprintln!("home: {h}"),
            Err(e) => eprintln!("home error: {e}"),
        }
        match sftp_list(&srv, &path, true) {
            Ok(es) => {
                eprintln!("{} entries:", es.len());
                for e in es.iter().take(20) {
                    eprintln!("  {:<30} dir={} size={}", e.name, e.is_dir, e.size);
                }
            }
            Err(e) => eprintln!("list error: {e}"),
        }
        return;
    }

    if args.len() >= 4 && args[1] == "--sftp-preview-test" {
        // --sftp-preview-test <[user@]host[:port]> <remote_path> [password]
        // Exercises the remote-preview pipeline headlessly: fetch → QuickLook.
        let raw = args[2].clone();
        let (user, hostport) = raw.split_once('@').map_or(("", raw.as_str()), |(u, h)| (u, h));
        let (host, port) = hostport
            .rsplit_once(':')
            .filter(|(_, p)| p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty())
            .map(|(h, p)| (h.to_string(), p.parse().unwrap_or(0)))
            .unwrap_or((hostport.to_string(), 0));
        let password = args.get(4).cloned();
        let srv = SftpServer {
            name: host.clone(),
            host,
            user: user.to_string(),
            port,
            key: String::new(),
            use_password: password.is_some(),
            auto_reopen: false,
        };
        if let Some(pw) = &password {
            keychain_set_password(&srv, pw);
        }
        let remote = PathBuf::from(&args[3]);
        let local = remote_preview_temp(&remote);
        if let Some(parent) = local.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let r = remote.to_string_lossy().replace('"', "");
        let l = local.to_string_lossy().replace('"', "");
        eprintln!("fetching {r} -> {l}");
        match sftp_batch(&srv, &format!("get \"{r}\" \"{l}\""), true) {
            Ok(_) => {
                let bytes = fs::metadata(&local).map(|m| m.len()).unwrap_or(0);
                eprintln!("downloaded {bytes} bytes");
                match build_preview(&local) {
                    Some(img) => {
                        let sz = img.size(0);
                        eprintln!("build_preview OK: {}x{}", sz.width.0, sz.height.0);
                    }
                    None => eprintln!("build_preview FAILED"),
                }
                if is_pdf(&remote) {
                    match render_pdf_page(&local, 0) {
                        Some((img, count)) => {
                            let sz = img.size(0);
                            eprintln!("render_pdf_page OK: {}x{}, {count} page(s)", sz.width.0, sz.height.0);
                        }
                        None => eprintln!("render_pdf_page FAILED"),
                    }
                }
            }
            Err(e) => eprintln!("download error: {e}"),
        }
        return;
    }

    if args.len() >= 3 && args[1] == "--cloud-test" {
        use std::os::macos::fs::MetadataExt;
        let p = PathBuf::from(&args[2]);
        match fs::metadata(&p) {
            Ok(m) => {
                let flags = m.st_flags();
                eprintln!("st_flags = 0x{flags:08X}");
                eprintln!("SF_DATALESS set = {}", flags & SF_DATALESS != 0);
                eprintln!("is_dataless() = {}", is_dataless(&p));
                eprintln!("cloud_kind = {:?}", cloud_kind(&p).map(|k| match k {
                    CloudKind::ICloud => "iCloud",
                    CloudKind::Provider => "Provider",
                }));
            }
            Err(e) => eprintln!("stat error: {e}"),
        }
        return;
    }

    if args.len() >= 2 && args[1] == "--script-test" {
        let dir = ensure_scripts_dir();
        eprintln!("scripts dir: {:?}", dir);
        let acts = discover_script_actions();
        eprintln!("discovered {} action(s):", acts.len());
        for a in &acts {
            eprintln!(
                "  {:<20} types={:?}  applies(png={}, folder={})",
                a.name,
                a.types,
                script_action_applies(a, "photo.png", false),
                script_action_applies(a, "MyFolder", true),
            );
        }
        // Execute "Copy Path" (if present) on a sample path to confirm it runs.
        if let Some(cp) = acts.iter().find(|a| a.name == "Copy Path") {
            let out = Command::new(&cp.path)
                .arg("/tmp/folio-script-test.txt")
                .output();
            eprintln!("ran Copy Path -> exit {:?}", out.map(|o| o.status.code()));
        }
        return;
    }

    // Parse a filter query and print the operators + a few match checks.
    if args.len() >= 3 && args[1] == "--filter-test" {
        let fq = FilterQuery::parse(&args[2]);
        eprintln!("text={:?}", fq.text);
        eprintln!("kinds={}", fq.kinds.len());
        eprintln!("exts={:?}", fq.exts);
        eprintln!("size={}", fq.size.is_some());
        eprintln!("after={} before={}", fq.after.is_some(), fq.before.is_some());
        eprintln!("content={:?}", fq.content);
        // Match a few synthetic entries (name, is_dir, size, mtime=now).
        let now = Some(SystemTime::now());
        let cases: &[(&str, bool, u64)] = &[
            ("report.pdf", false, 2_000_000),
            ("photo.png", false, 500_000),
            ("notes.txt", false, 1_000),
            ("Projects", true, 0),
            ("archive.zip", false, 50_000_000),
        ];
        for (n, d, s) in cases {
            eprintln!("  {:>16}  match={}", n, fq.matches_entry(n, *d, *s, now));
        }
        return;
    }

    // Synthetic, disk-free validation of typo ranking.
    if args.len() >= 2 && args[1] == "--typo-test" {
        let root = PathBuf::from("/Users/example");
        let mk = |p: &str, is_dir: bool| IndexEntry::new(&root, PathBuf::from(p), is_dir);
        let index = FileIndex {
            root: root.clone(),
            partial: false,
            entries: vec![
                mk("/Users/example/Documents", true),
                mk("/Users/example/Downloads", true),
                mk("/Users/example/Music", true),
                mk("/Users/example/go/pkg/mod/x/spec-example-documents", true),
                mk("/Users/example/Documents/foo/DocumentSummaryInformation", false),
                mk("/Users/example/Documents/report.docx", false),
            ],
        };
        for q in ["documents", "dcouments", "documnets", "dwnloads", "musc"] {
            let hits = index.search(q, 3, &Frecency::default());
            eprintln!(
                "{:?} -> {:?}",
                q,
                hits.iter().map(|h| h.name.clone()).collect::<Vec<_>>()
            );
        }
        return;
    }

    // Hidden timing bench: `folio --dir-bench <path>` reports how long each
    // load phase takes for a real folder.
    if args.len() >= 3 && args[1] == "--dir-bench" {
        let p = PathBuf::from(&args[2]);

        let t = std::time::Instant::now();
        let fast = read_entries_fast(&p);
        eprintln!(
            "read_entries_fast: {} entries in {} ms",
            fast.len(),
            t.elapsed().as_millis()
        );

        let t = std::time::Instant::now();
        let full = read_entries(&p);
        eprintln!(
            "read_entries (stat each): {} entries in {} ms",
            full.len(),
            t.elapsed().as_millis()
        );

        // Distinct file types (what prewarm actually builds).
        let mut types: HashSet<String> = HashSet::new();
        for e in &fast {
            if let Some(k) = icon_key(&e.path(&p)) {
                types.insert(k);
            }
        }
        eprintln!("distinct file types: {}", types.len());

        ensure_base_icons();
        // Separate iconForFile from TIFFRepresentation to see which is slow.
        for e in fast.iter().filter(|e| !e.is_dir).take(3) {
            let path = e.path(&p);
            let ps = path.to_str().unwrap();
            let ws = NSWorkspace::sharedWorkspace();
            let ns = NSString::from_str(ps);
            let t1 = std::time::Instant::now();
            let img = ws.iconForFile(&ns);
            let icon_ms = t1.elapsed().as_millis();
            let t2 = std::time::Instant::now();
            let _ = img.TIFFRepresentation();
            let tiff_ms = t2.elapsed().as_millis();
            eprintln!("{}: iconForFile {icon_ms} ms, TIFFRepresentation {tiff_ms} ms", e.name);
        }

        let t = std::time::Instant::now();
        let mut total_tiff = 0u128;
        let mut seen: HashSet<String> = HashSet::new();
        for e in &fast {
            if e.is_dir {
                continue;
            }
            let path = e.path(&p);
            if let Some(k) = icon_key(&path) {
                if !seen.insert(k) {
                    continue;
                }
                let t1 = std::time::Instant::now();
                let _ = icon_tiff(&path);
                total_tiff += t1.elapsed().as_millis();
            }
        }
        eprintln!(
            "all distinct icon TIFF fetches: {} types in {} ms (total wall {} ms)",
            seen.len(),
            total_tiff,
            t.elapsed().as_millis()
        );
        return;
    }

    let app = Application::new();
    // Folders handed to us by macOS (\`open .\` once Folio is the default
    // folder app, Open With, drops on the Dock icon). They can arrive before
    // the window exists, so they're queued and handled once the app runs.
    let (url_tx, url_rx) = futures::channel::mpsc::unbounded::<Vec<String>>();
    app.on_open_urls(move |urls| {
        let _ = url_tx.unbounded_send(urls);
    });
    // Re-open the window when the Dock icon is clicked after the last window was
    // closed (otherwise the app stays running with no way to show it).
    app.on_reopen(|cx: &mut App| {
        if cx.windows().is_empty() {
            open_main_window(cx);
            cx.activate(true);
        }
    });
    app.run(|cx: &mut App| {
        // Load the saved theme into both the render-side copy and the global.
        let saved_theme = load_theme();
        set_active_theme(saved_theme);
        cx.set_global(ThemeGlobal(saved_theme));

        // Load feature prefs (terminal / preview / info), all off by default.
        let saved_prefs = load_prefs();
        SHOW_HIDDEN.store(saved_prefs.show_hidden, Ordering::Relaxed);
        set_active_prefs(saved_prefs);
        cx.set_global(PrefsGlobal(saved_prefs));

        // Load key bindings.
        let saved_keymap = load_keymap();
        set_active_keymap(saved_keymap.clone());
        cx.set_global(KeymapGlobal(saved_keymap));

        // Shared update-check state (Settings drives it, the main window
        // installs from it).
        cx.set_global(UpdateCheckGlobal::default());

        // Load the icon pack (if any).
        let saved_pack = load_icon_pack();
        set_active_icon_pack(saved_pack.clone());
        cx.set_global(IconPackGlobal(saved_pack));

        // Load the menu style; unless the user chose menu colors, derive them
        // from the active theme so menus match (incl. light themes).
        let mut saved_menu = load_menu_style();
        saved_menu.follow_theme(&saved_theme);
        set_active_menu(saved_menu);
        cx.set_global(MenuStyleGlobal(saved_menu));

        // Load saved SFTP servers.
        let saved_servers = load_sftp_servers();
        set_active_sftp_servers(saved_servers.clone());
        cx.set_global(SftpServersGlobal(saved_servers));

        // Load the app-icon background and apply it to the Dock icon.
        let saved_icon_bg = load_icon_bg();
        set_active_icon_bg(saved_icon_bg.clone());
        refresh_dock_icon(&saved_icon_bg);

        // Menu bar: app menu with Settings + Quit, plus their shortcuts.
        cx.bind_keys([
            KeyBinding::new("cmd-,", OpenSettings, None),
            KeyBinding::new("cmd-q", Quit, None),
        ]);
        refresh_app_menus(cx);
        cx.on_action(|_: &Quit, cx: &mut App| cx.quit());
        cx.on_action(|_: &OpenSettings, cx: &mut App| open_settings(cx));

        open_main_window(cx);
        cx.activate(true);

        cx.spawn(async move |cx| {
            use futures::StreamExt;
            let mut rx = url_rx;
            while let Some(urls) = rx.next().await {
                let paths: Vec<PathBuf> = urls.iter().filter_map(|u| file_url_path(u)).collect();
                if !paths.is_empty() && cx.update(|cx| open_external_paths(paths, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
    });
}

/// A `file://` URL → its filesystem path (percent-decoded via NSURL).
fn file_url_path(url: &str) -> Option<PathBuf> {
    use objc2_foundation::{NSString, NSURL};
    let u = NSURL::URLWithString(&NSString::from_str(url))?;
    if !u.isFileURL() {
        return None;
    }
    Some(PathBuf::from(u.path()?.to_string()))
}

/// Show folders macOS asked us to open: each in a new tab of the main window
/// (a file opens its folder with it selected). Reopens the window if closed.
fn open_external_paths(paths: Vec<PathBuf>, cx: &mut App) {
    let live = || MAIN_VIEW.with(|v| v.borrow().as_ref().and_then(|w| w.upgrade()));
    if cx.windows().is_empty() || live().is_none() {
        open_main_window(cx);
    }
    if let Some(view) = live() {
        view.update(cx, |this, cx| {
            for p in paths {
                this.open_external(p, cx);
            }
        });
    }
    cx.activate(true);
}

/// Cached [`is_default_folder_app`] for the Settings toggle (asking Launch
/// Services on every repaint would be wasteful). Read once, then updated
/// whenever the toggle changes it.
static DEFAULT_FOLDER_APP: AtomicBool = AtomicBool::new(false);
static DEFAULT_FOLDER_APP_INIT: std::sync::Once = std::sync::Once::new();

fn default_folder_app_cached() -> bool {
    DEFAULT_FOLDER_APP_INIT.call_once(|| DEFAULT_FOLDER_APP.store(is_default_folder_app(), Ordering::Relaxed));
    DEFAULT_FOLDER_APP.load(Ordering::Relaxed)
}

/// The content type macOS uses for folders, and the bundle ids that can own it.
const FOLDER_UTI: &str = "public.folder";
const FOLIO_BUNDLE_ID: &str = "com.folio.app";
const FINDER_BUNDLE_ID: &str = "com.apple.finder";
const LS_ROLES_ALL: u32 = 0xFFFF_FFFF;

#[link(name = "CoreServices", kind = "framework")]
extern "C" {
    // CFStringRef arguments; NSString is toll-free bridged.
    fn LSSetDefaultRoleHandlerForContentType(content_type: *const std::ffi::c_void, role: u32, bundle_id: *const std::ffi::c_void) -> i32;
    fn LSCopyDefaultRoleHandlerForContentType(content_type: *const std::ffi::c_void, role: u32) -> *mut std::ffi::c_void;
}

/// Whether Folio is the system's default app for folders (`open .`).
fn is_default_folder_app() -> bool {
    use objc2_foundation::NSString;
    let ct = NSString::from_str(FOLDER_UTI);
    // SAFETY: CoreServices call with a valid CFString; the result follows the
    // Copy rule (+1), which Retained takes ownership of.
    let id = unsafe {
        let raw = LSCopyDefaultRoleHandlerForContentType(&*ct as *const NSString as *const std::ffi::c_void, LS_ROLES_ALL);
        if raw.is_null() {
            return false;
        }
        objc2::rc::Retained::<NSString>::from_raw(raw as *mut NSString)
    };
    id.is_some_and(|s| s.to_string().eq_ignore_ascii_case(FOLIO_BUNDLE_ID))
}

/// Make Folio (`on`) or Finder the default app for folders. Finder's own
/// windows are unaffected either way; this changes who answers `open <dir>`.
fn set_default_folder_app(on: bool) -> Result<(), String> {
    use objc2_foundation::NSString;
    let ct = NSString::from_str(FOLDER_UTI);
    let id = NSString::from_str(if on { FOLIO_BUNDLE_ID } else { FINDER_BUNDLE_ID });
    // SAFETY: both arguments are valid CFStrings for the duration of the call.
    let status = unsafe {
        LSSetDefaultRoleHandlerForContentType(
            &*ct as *const NSString as *const std::ffi::c_void,
            LS_ROLES_ALL,
            &*id as *const NSString as *const std::ffi::c_void,
        )
    };
    if status == 0 { Ok(()) } else { Err(i18n::fmt_default_app_refused(status)) }
}

/// Open the main explorer window.
fn open_main_window(cx: &mut App) {
    let bounds = Bounds::centered(None, size(px(1100.0), px(720.0)), cx);
    let _ = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                // No title text; transparent so our own colored bar shows.
                title: None,
                appears_transparent: true,
                ..Default::default()
            }),
            ..Default::default()
        },
        |window, cx| {
            let view = cx.new(|cx| {
                let mut finder = Folio::new(load_last_dir(), cx);
                finder.prewarm_icons(cx);
                finder.build_index(cx);
                // Quietly check GitHub for a newer release (shows a banner if so).
                finder.check_for_update(cx);
                // Reopen last run's tabs + split (else the last folder), then
                // fill each pane's metadata in the background.
                finder.restore_session();
                for pane in 0..finder.panes.len() {
                    finder.reload_pane(pane, cx);
                }
                // Reconnect any SFTP servers marked "reconnect on launch".
                for server in sftp_servers().into_iter().filter(|s| s.auto_reopen) {
                    finder.connect_sftp(server, cx);
                }
                finder
            });
            // Focus the root so it receives keystrokes (Cmd+P) immediately.
            window.focus(&view.read(cx).focus);
            MAIN_VIEW.with(|v| *v.borrow_mut() = Some(view.downgrade()));
            view
        },
    );
}
