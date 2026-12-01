//! Folio — a fast, snappy file manager for macOS.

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
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{
    actions, App, Application, Bounds, KeyBinding, Menu, MenuItem, prelude::*, px, size,
    TitlebarOptions, WindowBounds, WindowOptions,
};

use crate::app::Folio;
use crate::config::{
    load_icon_bg, load_icon_pack, load_keymap, load_last_dir, load_menu_style,
    load_prefs, load_theme, UpdateCheckGlobal,
};
use crate::fs_listing::SHOW_HIDDEN;
use crate::keymap::{KeymapGlobal, set_active_keymap};
use crate::prefs::{PrefsGlobal, set_active_prefs};
use crate::settings::open_settings;
use crate::sftp::{
    load_sftp_servers, set_active_sftp_servers, sftp_servers, SftpServersGlobal,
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

static DEFAULT_FOLDER_APP: AtomicBool = AtomicBool::new(false);
static DEFAULT_FOLDER_APP_INIT: std::sync::Once = std::sync::Once::new();

/// Read the Launch Services default once for the Settings toggle. Toggling
/// it updates the cached value.
fn default_folder_app_cached() -> bool {
    DEFAULT_FOLDER_APP_INIT.call_once(|| DEFAULT_FOLDER_APP.store(is_default_folder_app(), Ordering::Relaxed));
    DEFAULT_FOLDER_APP.load(Ordering::Relaxed)
}

// The folder content type and the app bundle IDs that can handle it.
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
