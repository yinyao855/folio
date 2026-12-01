//! Folio — a fast, snappy file manager for macOS.

mod app;
mod config;
mod fs_listing;
mod fs_ops;
mod i18n;
mod icon_thumbnail;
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

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{
    actions, App, Application, Bounds, KeyBinding, Menu, MenuItem, prelude::*, px, size,
    Context, Pixels, TitlebarOptions, Window, WindowBounds, WindowHandle, WindowOptions,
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

// App-wide commands also work when Settings or no explorer has focus.
actions!(folio, [NewWindow, OpenSettings, Quit]);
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

#[derive(Clone, PartialEq, gpui::Action)]
#[action(namespace = folio, no_json)]
enum DockAction {
    Find,
    GoToFolder,
    Connect,
    Folder(PathBuf),
}

#[derive(Default)]
struct FolioWindows {
    /// Most recently active explorer last, even when Settings has focus.
    handles: Vec<WindowHandle<Folio>>,
    /// All explorers share one on-disk restart snapshot.
    saved_session: String,
}
impl gpui::Global for FolioWindows {}

impl FolioWindows {
    fn mark_active(&mut self, handle: WindowHandle<Folio>) {
        self.handles.retain(|w| *w != handle);
        self.handles.push(handle);
    }
}

struct SidebarPins {
    bookmarks: Vec<PathBuf>,
    groups: Vec<model::Group>,
}
impl gpui::Global for SidebarPins {}

struct FolderHistory {
    recents: Vec<PathBuf>,
    visits: search::VisitLog,
}
impl gpui::Global for FolderHistory {}

fn active_folio(cx: &App) -> Option<WindowHandle<Folio>> {
    cx.active_window().and_then(|w| w.downcast::<Folio>())
        .or_else(|| cx.global::<FolioWindows>().handles.last().copied())
}

/// Native actions may arrive inside an update of the very window they target.
fn with_active_folio(
    cx: &mut App,
    run: impl FnOnce(&mut Folio, &mut Window, &mut Context<Folio>) + 'static,
) {
    cx.defer(move |cx| {
        if active_folio(cx).is_none() {
            open_main_window(cx);
        }
        if let Some(handle) = active_folio(cx) {
            cx.activate(true);
            let _ = handle.update(cx, |view, window, cx| {
                window.activate_window();
                window.focus(&view.focus);
                run(view, window, cx);
            });
        }
    });
}

fn dock_menu_items(recents: &[PathBuf], last_dir: impl FnOnce() -> PathBuf) -> Vec<MenuItem> {
    let s = i18n::s();
    let mut items = vec![
        MenuItem::action(s.new_window, NewWindow),
        MenuItem::action(s.find_menu, DockAction::Find),
        MenuItem::separator(),
        MenuItem::action(s.go_to_folder, DockAction::GoToFolder),
        MenuItem::action(s.connect_to_server_menu, DockAction::Connect),
    ];
    let mut seen = HashSet::new();
    let mut folders: Vec<_> = recents.iter()
        .filter(|path| seen.insert(*path) && path.is_dir())
        .take(10).cloned().collect();
    if folders.is_empty() {
        let last = last_dir();
        if last.is_dir() {
            folders.push(last);
        }
    }
    if !folders.is_empty() {
        items.push(MenuItem::separator());
        for path in folders {
            items.push(MenuItem::action(model::path_label(&path), DockAction::Folder(path)));
        }
    }
    items
}

fn refresh_dock_menu(cx: &mut App) {
    cx.set_dock_menu(dock_menu_items(&cx.global::<FolderHistory>().recents, load_last_dir));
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
                MenuItem::action(strings.new_window, NewWindow),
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
    refresh_dock_menu(cx);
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
        if active_folio(cx).is_none() {
            open_main_window(cx);
            cx.activate(true);
        }
    });
    app.run(|cx: &mut App| {
        cx.set_global(FolioWindows::default());
        cx.set_global(app::SearchIndex::default());
        cx.set_global(icon_thumbnail::IconThumbnails::default());
        cx.set_global(SidebarPins {
            bookmarks: config::read_path_list("bookmarks.txt"),
            groups: config::load_groups(),
        });
        cx.set_global(FolderHistory {
            recents: config::read_path_list("recents.txt"),
            visits: search::VisitLog::load(),
        });
        cx.on_window_closed(|cx| {
            let live = cx.windows();
            cx.global_mut::<FolioWindows>().handles.retain(|w| live.contains(&(*w).into()));
        }).detach();
        // Load the saved theme into both the render-side copy and the global.
        let saved_theme = load_theme();
        set_active_theme(saved_theme);
        cx.set_global(ThemeGlobal(saved_theme));

        // Load the saved preferences.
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
            KeyBinding::new("cmd-n", NewWindow, None),
            KeyBinding::new("cmd-,", OpenSettings, None),
            KeyBinding::new("cmd-q", Quit, None),
        ]);
        refresh_app_menus(cx);
        cx.on_action(|_: &NewWindow, cx| cx.defer(|cx| open_folio_window(None, false, cx)));
        cx.on_action(|action: &DockAction, cx| {
            let action = action.clone();
            with_active_folio(cx, move |view, window, cx| view.run_dock_action(action, window, cx));
        });
        cx.on_action(|_: &Quit, cx: &mut App| cx.quit());
        cx.on_action(|_: &OpenSettings, cx: &mut App| open_settings(cx));

        open_main_window(cx);
        cx.activate(true);

        // Finder favorites can change while Folio is running with no windows.
        let mut previous = (macos::sidebar_favorites(), macos::finder_favorites_needs_permission());
        cx.spawn(async move |cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(3)).await;
                let current = cx.background_spawn(async {
                    (macos::sidebar_favorites(), macos::finder_favorites_needs_permission())
                }).await;
                if current != previous {
                    previous = current;
                    if cx.update(|cx| {
                        macos::ensure_dynamic_sidebar_icons();
                        cx.refresh_windows();
                    }).is_err() { break; }
                }
            }
        }).detach();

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

/// Show folders macOS asked us to open in the most recently active explorer
/// (a file opens its folder with it selected). Reopens the window if closed.
fn open_external_paths(paths: Vec<PathBuf>, cx: &mut App) {
    with_active_folio(cx, move |view, _, cx| {
        for path in paths {
            view.open_external(path, cx);
        }
    });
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
    open_folio_window(None, true, cx);
}

/// macOS positions windows relative to their display. Wrap near the edge so
/// repeated New Window actions keep their title bars reachable.
fn cascade_bounds(mut bounds: Bounds<Pixels>, display: Bounds<Pixels>) -> Bounds<Pixels> {
    let offset = px(28.);
    let available = size((display.size.width - offset).max(px(1.)), (display.size.height - offset).max(px(1.)));
    bounds.size = bounds.size.min(&available);
    let next = bounds.origin + gpui::point(offset, offset);
    let limit = display.bottom_right() - gpui::point(bounds.size.width, bounds.size.height);
    bounds.origin = gpui::point(
        if next.x > limit.x { display.origin.x } else { next.x.max(display.origin.x) },
        if next.y > limit.y { display.origin.y } else { next.y.max(display.origin.y) },
    );
    bounds
}

fn open_folio_window(initial_dir: Option<PathBuf>, restore_session: bool, cx: &mut App) {
    build_folio_window(initial_dir, None, restore_session, cx);
}

fn build_folio_window(
    initial_dir: Option<PathBuf>, remote: Option<sftp::SftpServer>, restore_session: bool, cx: &mut App,
) {
    let previous = active_folio(cx).and_then(|h| h.update(cx, |_, w, cx| {
        w.display(cx).map(|display| (cascade_bounds(w.bounds(), display.bounds()), display.id()))
    }).ok().flatten());
    let display_id = previous.map(|(_, id)| id);
    let bounds = previous.map(|(bounds, _)| bounds)
        .unwrap_or_else(|| Bounds::centered(None, size(px(1100.), px(720.)), cx));
    let opened = cx.open_window(
        WindowOptions {
            display_id,
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                appears_transparent: true,
                ..Default::default()
            }),
            ..Default::default()
        },
        |window, cx| {
            let handle = WindowHandle::<Folio>::new(window.window_handle().window_id());
            let view = cx.new(|cx| {
                let mut finder = Folio::new(initial_dir.unwrap_or_else(load_last_dir), handle, cx);
                finder.panes[0].tabs[0].remote = remote;
                finder.prewarm_icons(cx);
                finder.refresh_index_if_stale(cx);
                if restore_session {
                    finder.check_for_update(cx);
                    finder.restore_session();
                }
                for pane in 0..finder.panes.len() {
                    finder.reload_pane(pane, cx);
                }
                if restore_session {
                    for server in sftp_servers().into_iter().filter(|s| s.auto_reopen) {
                        finder.connect_sftp(server, cx);
                    }
                }
                cx.observe_window_activation(window, move |view, w, cx| {
                    if w.is_window_active() {
                        cx.global_mut::<FolioWindows>().mark_active(handle);
                        view.save_session(cx);
                    }
                }).detach();
                finder
            });
            let weak_view = view.downgrade();
            window.on_window_should_close(cx, move |_, cx| {
                let _ = weak_view.update(cx, |view, cx| view.save_session(cx));
                true
            });
            window.focus(&view.read(cx).focus);
            view
        },
    );
    if let Ok(handle) = opened {
        cx.global_mut::<FolioWindows>().mark_active(handle);
        cx.activate(true);
    }
}
