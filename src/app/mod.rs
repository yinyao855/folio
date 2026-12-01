mod navigation;
mod tabs;
pub(crate) mod file_ops;
mod context_menu;
mod palette;
mod preview_ui;
mod sidebar;
pub(crate) mod views;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

use gpui::{
    Animation, AnimationExt, AnyElement, Bounds, ClickEvent, Context, CursorStyle, div,
    ease_out_quint, ElementInputHandler, Entity, EntityInputHandler, FocusHandle, MouseButton,
    MouseDownEvent, MouseMoveEvent, point, prelude::*, px, relative, rgb, rgba, ScrollHandle,
    size, Task, UniformListScrollHandle, UTF16Selection, Window,
};

use crate::i18n;
use crate::{
    CloseTab, FocusSearch, GoApplications, GoBack, GoComputer, GoForward, GoHome, MoveToTrash,
    NewFolder, NewTab, ToggleSidebar, ViewColumns, ViewGallery, ViewIcons, ViewList,
};
use crate::config::{
    config_file, config_string, current_app_bundle, DMG_URL, download_and_verify_update,
    fetch_latest_tag, home_dir, launch_swap_and_relaunch, parse_version,
    read_string_list, UpdateCheck, UpdateCheckGlobal, UpdateStatus,
    write_config_string,
};
use crate::fs_listing::{dir_sig, FolderWatcher, forget_column_listing, FsBatch, resort_column_cache};
use crate::fs_ops::{FileJob, UndoEntry};
use crate::keymap::{KeymapGlobal, set_active_keymap, utf16_at};
use crate::macos::{
    copy_files_to_pasteboard, decode_icon, ensure_base_icons, ensure_dynamic_sidebar_icons, ensure_sidebar_icons,
    folder_dir_path, ICON_CACHE, icon_key, icon_tiff, rescan_sidebar_now,
};
use crate::model::{
    BatchRename, ClipboardMode, ColumnWidths, ConfirmDropMove, ConflictDialog, ContextMenu, FileClipboard, FOLDER_KEY, format_size, Group, InfoPanel,
    items_label, PaletteItem, Pane, Rename, Resize, ScrollDrag, SidebarTarget, SPLIT_ANIM_MS, Tab,
    clear_drag_flags, DIR_DRAG_LIVE, FOLDER_DRAG_LIVE, FolderDrag, TAB_H, TAB_DRAG_LIVE, TabDrag, TextField, TITLEBAR_H, ViewMode,
};
use crate::prefs::{
    apply_prefs, prefs, PrefsGlobal, set_active_prefs, sort_key_from_name, sort_key_name,
    view_mode_from_key, view_mode_key,
};
use crate::preview::{MediaPlayback, PREVIEW_W_DEFAULT, PreviewContent};
use crate::search::FileIndex;
use crate::settings::Settings;
use crate::sftp::{ServerForm, set_active_sftp_servers, SftpServersGlobal};
use crate::theme::{
    clear_icon_cache, decode_image_file, IconPackGlobal, MenuStyleGlobal, pack_icon_path,
    set_active_icon_pack, set_active_menu, set_active_theme, Theme, theme, ThemeGlobal,
};
use crate::ui_widgets::fps_overlay;

/// One home-directory index and at most one background walk across all windows.
#[derive(Default)]
pub(crate) struct SearchIndex {
    files: Option<Arc<FileIndex>>,
    walk: Option<Arc<std::sync::atomic::AtomicBool>>,
    open_palettes: usize,
    idle_timer: Option<Task<()>>,
    built: Option<Instant>,
    build_time: Duration,
}
impl gpui::Global for SearchIndex {}

/// The root view: a workspace of one or two side-by-side panes.
pub(crate) struct Folio {
    pub(crate) panes: Vec<Pane>,
    window: gpui::WindowHandle<Folio>,
    native_title: String,
    quick_look_panel: Option<crate::macos::quick_look::QuickLook>,
    quick_look_source: crate::macos::quick_look::SourceFrame,
    quick_look_focus: Option<navigation::QuickLookFocus>,
    pane_widths: [Rc<Cell<f32>>; 2],
    gallery_bounds: [Rc<Cell<(f32, f32)>>; 2],
    column_scrolls: RefCell<HashMap<(usize, usize), ScrollHandle>>,
    active_pane: usize,
    last_closed_dir: Option<PathBuf>,
    hover_epoch: u64,
    last_folders_first: bool,
    last_show_hidden: bool,
    /// Left pane's width fraction when two panes are shown (0.2..0.8).
    split_ratio: f32,
    /// In-progress divider drag: (cursor x at grab, split_ratio at grab).
    divider_drag: Option<(f32, f32)>,
    /// Bumped whenever the pane layout changes (split created or collapsed) so
    /// the one-shot open/close width animations restart.
    split_epoch: usize,
    /// Set when the split collapses back to one pane: the surviving pane's
    /// starting width fraction and whether it's anchored to the right edge
    /// (i.e. the *left* pane was the one removed). Drives the grow animation.
    collapse_anim: Option<(f32, bool)>,
    /// True while the scrollbar-fade repaint ticker task is alive.
    fade_ticker: bool,
    bookmarks: Vec<PathBuf>,
    /// User-defined sidebar groups (when the feature is enabled).
    groups: Vec<Group>,
    /// Open sidebar context menu: (x, y, what was clicked).
    sidebar_menu: Option<(f32, f32, SidebarTarget)>,
    /// Open "New Group" naming dialog: the name being typed (None = closed).
    group_dialog: Option<String>,
    new_file_dialog: Option<(usize, String)>,
    new_file_name_check: Option<Result<(), &'static str>>,
    new_file_name_check_task: Option<Task<()>>,
    /// Sidebar section titles the user has collapsed (hidden their items).
    collapsed_sections: HashSet<String>,
    resize: Option<Resize>,
    scroll_drag: Option<ScrollDrag>,
    /// In-progress drag of a List view's horizontal scrollbar thumb:
    /// (pane, cursor x at grab, columns scrolled at grab).
    hbar_drag: Option<(usize, f32, f32)>,
    // Command palette (Cmd+P).
    pub(crate) focus: FocusHandle,
    palette_open: bool,
    query: String,
    /// Text-cursor position in `query`, as a char index (0..=char count).
    query_cursor: usize,
    /// Selection anchor (char index). When `Some` and different from the cursor,
    /// the range between them is selected; Cmd+A selects all, Option+Shift+Arrow
    /// extends by word. `None` means no selection.
    query_anchor: Option<usize>,
    /// Past palette queries (newest last), when the history setting is on.
    palette_hist: Vec<String>,
    /// Which history entry is being browsed with Up/Down (None = live query).
    palette_hist_pos: Option<usize>,
    palette_items: Vec<PaletteItem>,
    selected: usize,
    /// The palette's ⌘K actions panel: selected action index (None = closed).
    palette_actions: Option<usize>,
    search_gen: u64,
    palette_scroll: ScrollHandle,
    fda_prompt: bool,
    index_dirty: bool,
    context_menu: Option<ContextMenu>,
    /// In-progress inline rename, if any.
    rename: Option<Rename>,
    /// Open "Sort By" dropdown: (pane, x, y) in window coords.
    sort_menu: Option<(usize, f32, f32)>,
    /// Pending "move to Trash" confirmation: (pane, paths).
    confirm_delete: Option<(usize, Vec<PathBuf>)>,
    confirm_drop_move: Option<ConfirmDropMove>,
    conflict_dialog: Option<ConflictDialog>,
    /// Monotonic counter tagging each directory load (for stale-result guards).
    next_load_gen: u64,
    /// Live FSEvents watching of the shown folders (`None` if it couldn't start;
    /// the 1 s poller then covers everything).
    watcher: Option<FolderWatcher>,
    /// The folder set last handed to `watcher`.
    watch_dirs: Vec<PathBuf>,
    /// In-progress marquee (box) selection: (pane, start, current) window coords.
    marquee: Option<(usize, (f32, f32), (f32, f32))>,
    /// A left-press on a draggable row: (pane, path, press position). Promoted to
    /// a native OS drag once the cursor moves past a small threshold.
    pub(crate) drag_candidate: Option<(usize, PathBuf, (f32, f32))>,
    /// Open "Connect to Server" dialog: the URL being typed (None = closed).
    server_dialog: Option<ServerForm>,
    /// First-run SSH prompt (choose ~/.ssh vs. credentials) — shown once.
    ssh_ask: bool,
    /// Recently-connected server URLs (most recent first).
    server_history: Vec<String>,
    /// State of the self-updater's banner. `None` = up to date / not checked /
    /// dismissed.
    update: Option<UpdateStatus>,
    inspector_closed: bool,
    gallery_pending: HashSet<PathBuf>,
    media: Option<MediaPlayback>,
    media_updates: Option<Task<()>>,
    media_scrub: Option<Bounds<gpui::Pixels>>,
    /// Current page of the inspector's PDF preview (0-based; reset on focus).
    preview_page: usize,
    /// Preview pipeline: newest request id (older results are dropped), the
    /// in-flight (path, started) for the spinner, and the last preview shown
    /// (kept, dimmed, while the next one loads).
    preview_req: u64,
    preview_loading: Option<(PathBuf, Instant)>,
    preview_last: Option<std::sync::Weak<PreviewContent>>,
    /// The item the preview scroll positions belong to (reset on change).
    preview_for: Option<PathBuf>,
    preview_text_scroll: UniformListScrollHandle,
    preview_scroll: ScrollHandle,
    /// Inspector width, and an in-progress drag of its edge (x, width at grab).
    preview_w: f32,
    preview_drag: Option<(f32, f32)>,
    /// PDF preview zoom (1.0 = fit width) and its page scroll.
    pdf_zoom: f32,
    pdf_scroll: UniformListScrollHandle,
    /// The row the mouse is currently over: (pane, path). Enter renames it
    /// even when nothing is selected (point-and-rename).
    pub(crate) hovered: Option<(usize, PathBuf)>,
    /// Where a file drag would land right now: (pane, Some(display row)) for
    /// a folder row, (pane, None) for the pane's own directory. Computed from
    /// the drag position on every synthesized drag-move — one source of truth,
    /// so the highlight can't flicker between panes.
    drop_hover: Option<(usize, Option<usize>)>,
    /// Last SFTP error (connection/listing), shown as a banner until cleared.
    remote_error: Option<String>,
    /// Waterfall sidebar tree: which folders are expanded, their cached child
    /// subfolders, and which are being loaded (to avoid duplicate reads).
    waterfall_expanded: HashSet<PathBuf>,
    waterfall_children: HashMap<PathBuf, Vec<PathBuf>>,
    waterfall_pending: HashSet<PathBuf>,
    /// Each cached waterfall folder's mtime, so the folder watcher can spot an
    /// outside change and invalidate just that folder for a live refresh.
    waterfall_mtime: HashMap<PathBuf, SystemTime>,
    /// Cloud files with a download/evict in flight — shown with the syncing
    /// badge until the operation finishes and the listing is re-read.
    cloud_busy: HashSet<PathBuf>,
    /// A short status message (cloud sync, undo, …) shown as a neutral
    /// banner; the generation lets a stale auto-dismiss leave a newer one be.
    notice: Option<String>,
    notice_gen: u64,
    /// Bumped per Sync Now; the running sync watch stops when it's stale.
    cloud_sync_gen: u64,
    /// Background copies/moves in flight (the progress panel).
    jobs: Vec<FileJob>,
    next_job_id: u64,
    /// File operations that ⌘Z can reverse, newest last.
    undo_stack: Vec<UndoEntry>,
    /// Inverses of undone operations, for redo (cleared by a fresh action).
    redo_stack: Vec<UndoEntry>,
    /// The open Get Info card, if any.
    info_panel: Option<InfoPanel>,
    /// The open "Rename N Items" dialog, if any.
    batch_rename: Option<BatchRename>,
    /// Items put on the pasteboard by ⌘X: a paste of the same items moves
    /// them instead of copying.
    clipboard: Option<FileClipboard>,
    /// The pending delete confirmation is "Delete Immediately" (no Trash).
    delete_permanent: bool,
    /// Where a ⇧-arrow range selection started: (pane, item).
    kb_pivot: Option<(usize, PathBuf)>,
    /// The F1 shortcut reference, with its filter text, when open.
    shortcut_help: Option<String>,
    /// Bumped on every context-menu hover; a delayed flyout switch only
    /// applies if nothing was hovered since.
    menu_hover_gen: u64,
    last_locale: i18n::Locale,
    /// The Settings view shown by a Settings tab (created on first use).
    settings_view: Option<Entity<Settings>>,
    /// Text macOS is still composing (a dead key like ~ or ´ waiting for its
    /// next key, or an IME): the field it sits in and its length in chars,
    /// just before that field's cursor. Replaced when the composition ends.
    ime_marked: Option<(TextField, usize)>,
}

impl Folio {
    pub(crate) fn new(dir: PathBuf, window: gpui::WindowHandle<Folio>, cx: &mut Context<Self>) -> Self {
        let has_full_disk_access = crate::macos::has_full_disk_access();
        ensure_base_icons(); // real folder/file icons ready before first render
        ensure_sidebar_icons(); // Applications/Documents/… + Mac/home icons
        ensure_dynamic_sidebar_icons(); // cloud providers + mounted volumes
        cx.on_release(|this, cx| {
            if this.palette_open {
                SearchIndex::palette_closed(cx);
            }
        }).detach();
        cx.on_app_quit(|this, cx| {
            this.save_session(cx);
            std::future::ready(())
        }).detach();
        // Sync + repaint whenever the theme changes (e.g. from Settings).
        cx.observe_global::<ThemeGlobal>(|_, cx| {
            set_active_theme(cx.global::<ThemeGlobal>().0);
            cx.notify();
        })
        .detach();
        let mut last_build = None;
        cx.observe_global::<SearchIndex>(move |this, cx| {
            let built = cx.global::<SearchIndex>().built;
            if last_build == built { return; }
            last_build = built;
            if this.palette_open {
                if built.is_some() && !this.query.trim().is_empty()
                    && this.selected == 0 && this.palette_actions.is_none()
                {
                    this.refresh_palette(cx);
                }
                cx.notify();
            }
        }).detach();
        cx.observe_global::<crate::FolderHistory>(|_, cx| cx.notify()).detach();
        cx.observe_global::<crate::SidebarPins>(|this, cx| {
            let pins = cx.global::<crate::SidebarPins>();
            this.bookmarks.clone_from(&pins.bookmarks);
            this.groups.clone_from(&pins.groups);
            cx.notify();
        }).detach();
        // Sync + repaint whenever feature prefs change.
        cx.observe_global::<PrefsGlobal>(|this, cx| {
            let p = cx.global::<PrefsGlobal>().0;
            set_active_prefs(p);
            let locale = i18n::locale();
            if this.last_locale != locale {
                this.last_locale = locale;
                this.context_menu = None;
                if this.palette_open {
                    this.refresh_palette(cx);
                }
            }
            if this.last_folders_first != p.folders_first {
                this.last_folders_first = p.folders_first;
                for pane in &mut this.panes {
                    for tab in &mut pane.tabs {
                        tab.resort();
                        if tab.find_query.is_some() {
                            Self::recompute_tab_find(tab);
                        }
                    }
                }
                resort_column_cache(p.folders_first);
            }
            if this.last_show_hidden != p.show_hidden {
                this.last_show_hidden = p.show_hidden;
                this.refresh_all_panes(cx);
            }
            cx.notify();
        })
        .detach();
        // Sync + repaint whenever the saved SFTP servers change (from Settings).
        cx.observe_global::<SftpServersGlobal>(|_, cx| {
            set_active_sftp_servers(cx.global::<SftpServersGlobal>().0.clone());
            cx.notify();
        })
        .detach();
        // Sync + repaint whenever the menu style changes (e.g. from Settings).
        cx.observe_global::<MenuStyleGlobal>(|_, cx| {
            set_active_menu(cx.global::<MenuStyleGlobal>().0);
            cx.notify();
        })
        .detach();
        // Sync the keymap when it changes (e.g. from the Settings window).
        cx.observe_global::<KeymapGlobal>(|_, cx| {
            set_active_keymap(cx.global::<KeymapGlobal>().0.clone());
            cx.notify();
        })
        .detach();
        // React to the Settings window's update checks: an explicit check that
        // finds a new version shows the banner here (even a previously
        // dismissed one), and "Install & Relaunch" starts the self-update.
        cx.observe_global::<UpdateCheckGlobal>(|this, cx| {
            match cx.global::<UpdateCheckGlobal>().0.clone() {
                UpdateCheck::Available(tag) => {
                    this.update = Some(UpdateStatus::Available(tag));
                    cx.notify();
                }
                UpdateCheck::Install(tag)
                    if cx.global::<crate::FolioWindows>().handles.last() == Some(&this.window)
                        && !matches!(this.update, Some(UpdateStatus::Downloading(_))) =>
                {
                    this.update = Some(UpdateStatus::Available(tag));
                    this.start_self_update(cx);
                }
                _ => {}
            }
        })
        .detach();
        // Watch the visible folders for outside changes (a finishing download,
        // a file growing in place, files created/deleted by other apps) via
        // FSEvents: the watcher thread sends coalesced batches, drained here on
        // the main thread, and each affected pane/column is re-listed. The
        // reload re-applies the tab's sort and any active filter, so new files
        // land in the right spot immediately.
        let (fs_tx, mut fs_rx) = futures::channel::mpsc::unbounded::<FsBatch>();
        let watcher = FolderWatcher::spawn(fs_tx);
        let covered = watcher.as_ref().map(|w| w.covered.clone());
        cx.spawn(async move |this, cx| {
            use futures::StreamExt;
            while let Some(batch) = fs_rx.next().await {
                if this.update(cx, |this, cx| this.apply_fs_batch(batch, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        // Drives being plugged in / ejected (here or in Finder): redraw the
        // sidebar when the set of /Volumes entries changes, so a new USB stick
        // shows up without waiting for some unrelated repaint.
        cx.spawn(async move |this, cx| {
            let mut previous_access = has_full_disk_access;
            let mut last_volumes = Vec::new();
            let mut cloud = (Vec::new(), false);
            loop {
                cx.background_executor().timer(Duration::from_millis(1500)).await;
                if this.upgrade().is_none() { break; }
                let (access, volumes, volumes_changed, providers) = cx.background_spawn(async move {
                    let access = crate::macos::refresh_full_disk_access();
                    let mut volumes = Vec::new();
                    if access {
                        if let Ok(children) = fs::read_dir("/Volumes") {
                            volumes.extend(children.flatten().map(|e| e.file_name()));
                            volumes.sort();
                        }
                    }
                    let access_changed = access != previous_access;
                    if access_changed {
                        crate::macos::rescan_favorites_now();
                    }
                    let volumes_changed = volumes != last_volumes;
                    if access_changed || volumes_changed {
                        rescan_sidebar_now();
                    }
                    let providers = (crate::macos::sidebar_locations().0, crate::macos::cloud_storage_needs_permission());
                    (access, volumes, volumes_changed, providers)
                }).await;
                let granted = access && !previous_access;
                let changed = access != previous_access || volumes_changed || providers != cloud;
                previous_access = access;
                last_volumes = volumes;
                cloud = providers;
                if (granted || changed)
                    && this.update(cx, |this, cx| {
                        if granted {
                            ensure_sidebar_icons();
                            this.fda_prompt = false;
                            this.refresh_index_if_stale(cx);
                        }
                        ensure_dynamic_sidebar_icons();
                        cx.notify();
                    }).is_err()
                {
                    break;
                }
            }
        })
        .detach();
        // Fallback for what FSEvents can't see — network mounts, cloud folders
        // (providers add files without events), anything that failed to watch:
        // poll each such pane directory — and in Column view every open column
        // — once a second, off-thread so a slow network mount can't stall a
        // frame, and reload whatever changed. Background tabs are re-listed the
        // moment they're shown.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(1000))
                    .await;
                // Per pane: (root dir, deeper column dirs). Remote tabs aren't
                // on the local filesystem, so they're skipped.
                let dirs = match this.update(cx, |this, _| {
                    this.panes
                        .iter()
                        .map(|p| {
                            let t = p.tabs.get(p.active)?;
                            if t.remote.is_some() {
                                return None;
                            }
                            let chain = if t.view == ViewMode::Columns { t.col_chain.clone() } else { Vec::new() };
                            Some((t.current_dir.clone(), chain))
                        })
                        .collect::<Vec<_>>()
                }) {
                    Ok(d) => d,
                    Err(_) => break,
                };
                let sampled = dirs.clone();
                let covered = covered.clone();
                let sigs = cx
                    .background_spawn(async move {
                        // Folders FSEvents covers report `None` (no change).
                        let cov = covered.as_ref().map(|c| c.lock().unwrap().clone()).unwrap_or_default();
                        let sig = |d: &PathBuf| if crate::macos::is_finder_recents(d) || cov.contains(d) { None } else { dir_sig(d) };
                        sampled
                            .iter()
                            .map(|d| d.as_ref().map(|(root, chain)| (sig(root), chain.iter().map(sig).collect::<Vec<_>>())))
                            .collect::<Vec<_>>()
                    })
                    .await;
                let alive = this.update(cx, |this, cx| {
                    for (pane, (d, sig)) in dirs.into_iter().zip(sigs).enumerate() {
                        let (Some((dir, chain)), Some((root_sig, chain_sigs))) = (d, sig) else {
                            continue;
                        };
                        // Skip if the pane went away or navigated meanwhile, or
                        // is mid-load (its signature is re-stamped on landing).
                        if !this.pane_has_tabs(pane) || this.tab(pane).current_dir != dir || this.tab(pane).loading {
                            continue;
                        }
                        match (this.tab(pane).dir_sig, root_sig) {
                            (Some(prev), Some(now)) if prev != now => {
                                forget_column_listing(&dir);
                                this.reload_pane(pane, cx);
                            }
                            (None, Some(now)) => this.tab_mut(pane).dir_sig = Some(now),
                            _ => {}
                        }
                        // Column view: re-list any deeper column that changed.
                        if this.tab(pane).col_chain != chain {
                            continue;
                        }
                        let mut changed = false;
                        let tab = this.tab_mut(pane);
                        tab.col_sigs.retain(|k, _| chain.contains(k));
                        for (c, now) in chain.iter().zip(chain_sigs) {
                            let Some(now) = now else { continue };
                            match tab.col_sigs.insert(c.clone(), now) {
                                Some(prev) if prev != now => {
                                    forget_column_listing(c);
                                    changed = true;
                                }
                                _ => {}
                            }
                        }
                        if changed {
                            cx.notify();
                        }
                    }
                    // Same tick: live-refresh the waterfall tree's folders, and
                    // persist the tab/split layout if it changed.
                    this.refresh_waterfall(cx);
                    this.save_session(cx);
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
        // Hidden debug harness (FOLIO_MQ_SIM=1): drive a marquee + edge drag
        // programmatically and log what the auto-scroll loop does. Synthetic OS
        // mouse events don't reach gpui, so this is how the mechanics are
        // verified end-to-end in-process.
        if std::env::var_os("FOLIO_MQ_SIM").is_some() {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(3)).await;
                let _ = this.update(cx, |this, cx| {
                    if !this.pane_has_tabs(0) { return; }
                    let (top, bottom) = {
                        let st = this.tab(0).scroll_handle.0.borrow();
                        let b = st.base_handle.bounds();
                        let top = f64::from(b.origin.y) as f32;
                        (top, top + f64::from(b.size.height) as f32)
                    };
                    eprintln!("[mq-sim] viewport top={top:.0} bottom={bottom:.0}");
                    let mid = (top + bottom) / 2.0;
                    this.begin_marquee(0, 400.0, mid, cx);
                    // Drag 60px past the bottom edge and hold.
                    this.update_marquee(400.0, bottom + 60.0, cx);
                    eprintln!("[mq-sim] begin at y={mid:.0}, cur held at y={:.0}", bottom + 60.0);
                });
                cx.background_executor().timer(Duration::from_secs(3)).await;
                let _ = this.update(cx, |this, cx| {
                    if !this.pane_has_tabs(0) { return; }
                    eprintln!(
                        "[mq-sim] after 3s down: scrolled={:.0} selected={}",
                        this.current_scrolled(0),
                        this.tab(0).selection.len()
                    );
                    // Now hold 40px above the top edge — should scroll back up.
                    let top = {
                        let st = this.tab(0).scroll_handle.0.borrow();
                        f64::from(st.base_handle.bounds().origin.y) as f32
                    };
                    this.update_marquee(400.0, top - 40.0, cx);
                });
                cx.background_executor().timer(Duration::from_secs(3)).await;
                let _ = this.update(cx, |this, cx| {
                    if !this.pane_has_tabs(0) { return; }
                    eprintln!(
                        "[mq-sim] after 3s up: scrolled={:.0} selected={}",
                        this.current_scrolled(0),
                        this.tab(0).selection.len()
                    );
                    this.end_marquee(cx);
                    eprintln!("[mq-sim] done");
                });
            })
            .detach();
        }
        // Rebuild icons when the icon pack changes.
        cx.observe_global::<IconPackGlobal>(|this, cx| {
            set_active_icon_pack(cx.global::<IconPackGlobal>().0.clone());
            clear_icon_cache(cx);
            ensure_base_icons();
            ensure_sidebar_icons();
            ensure_dynamic_sidebar_icons();
            cx.notify();
            this.prewarm_icons(cx);
        })
        .detach();
        Self {
            panes: vec![Pane::new(dir)],
            active_pane: 0,
            last_closed_dir: None,
            hover_epoch: 0,
            last_folders_first: prefs().folders_first,
            last_show_hidden: prefs().show_hidden,
            split_ratio: 0.5,
            divider_drag: None,
            split_epoch: 0,
            collapse_anim: None,
            fade_ticker: false,
            window,
            native_title: String::new(),
            quick_look_panel: None,
            quick_look_source: Default::default(),
            quick_look_focus: None,
            pane_widths: Default::default(),
            gallery_bounds: Default::default(),
            column_scrolls: Default::default(),
            bookmarks: cx.global::<crate::SidebarPins>().bookmarks.clone(),
            groups: cx.global::<crate::SidebarPins>().groups.clone(),
            sidebar_menu: None,
            group_dialog: None,
            new_file_dialog: None,
            new_file_name_check: None,
            new_file_name_check_task: None,
            collapsed_sections: read_string_list("collapsed_sections.txt").into_iter().collect(),
            resize: None,
            scroll_drag: None,
            hbar_drag: None,
            focus: cx.focus_handle(),
            palette_open: false,
            query: String::new(),
            query_cursor: 0,
            query_anchor: None,
            palette_hist: read_string_list("palette_history.txt"),
            palette_hist_pos: None,
            palette_items: Vec::new(),
            selected: 0,
            palette_actions: None,
            search_gen: 0,
            palette_scroll: ScrollHandle::new(),
            fda_prompt: !has_full_disk_access,
            index_dirty: false,
            context_menu: None,
            rename: None,
            sort_menu: None,
            confirm_delete: None,
            confirm_drop_move: None,
            conflict_dialog: None,
            next_load_gen: 0,
            watcher,
            watch_dirs: Vec::new(),
            marquee: None,
            drag_candidate: None,
            server_dialog: None,
            ssh_ask: false,
            server_history: read_string_list("servers.txt"),
            update: None,
            inspector_closed: prefs().space_preview.inspector_starts_closed(),
            gallery_pending: HashSet::new(),
            media: None,
            media_updates: None,
            media_scrub: None,
            preview_page: 0,
            preview_req: 0,
            preview_loading: None,
            preview_last: None,
            preview_for: None,
            preview_text_scroll: UniformListScrollHandle::new(),
            preview_scroll: ScrollHandle::new(),
            preview_w: PREVIEW_W_DEFAULT,
            preview_drag: None,
            pdf_zoom: 1.0,
            pdf_scroll: UniformListScrollHandle::new(),
            hovered: None,
            drop_hover: None,
            remote_error: None,
            waterfall_expanded: HashSet::new(),
            waterfall_children: HashMap::new(),
            waterfall_pending: HashSet::new(),
            waterfall_mtime: HashMap::new(),
            cloud_busy: HashSet::new(),
            notice: None,
            notice_gen: 0,
            cloud_sync_gen: 0,
            jobs: Vec::new(),
            next_job_id: 0,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            info_panel: None,
            batch_rename: None,
            clipboard: None,
            delete_permanent: false,
            kb_pivot: None,
            shortcut_help: None,
            menu_hover_gen: 0,
            last_locale: i18n::locale(),
            settings_view: None,
            ime_marked: None,
        }
    }

    pub(crate) fn run_dock_action(&mut self, action: crate::DockAction, window: &mut Window, cx: &mut Context<Self>) {
        use crate::DockAction;
        self.close_palette(cx);
        self.context_menu = None;
        self.sidebar_menu = None;
        let pane = self.active_pane;
        match action {
            DockAction::Find | DockAction::GoToFolder => {
                if self.tab_opt(pane).is_none_or(|tab| tab.settings) {
                    self.new_tab_in(pane, cx);
                }
                if action == DockAction::Find {
                    self.tab_mut(pane).editing_path = None;
                    self.open_find(pane, cx);
                } else {
                    self.begin_path_edit(pane, window, cx);
                }
            }
            DockAction::Connect => self.open_server_dialog(cx),
            DockAction::Folder(dir) => {
                if self.tab_opt(pane).is_some_and(|tab| tab.settings || tab.remote.is_some()) {
                    self.open_folder_tab_at(pane, usize::MAX, dir, cx);
                } else {
                    self.navigate_to(dir, cx);
                }
            }
        }
        cx.notify();
    }

    // ----- pane / tab accessors -----

    fn pane(&self, ix: usize) -> &Pane {
        &self.panes[ix]
    }

    fn pane_mut(&mut self, ix: usize) -> &mut Pane {
        &mut self.panes[ix]
    }

    fn tab(&self, pane: usize) -> &Tab {
        self.panes[pane].active_tab()
    }

    fn tab_mut(&mut self, pane: usize) -> &mut Tab {
        self.panes[pane].active_tab_mut()
    }

    pub(crate) fn has_tabs(&self) -> bool {
        self.panes.iter().any(|p| !p.tabs.is_empty())
    }

    pub(crate) fn pane_has_tabs(&self, pane: usize) -> bool {
        self.panes.get(pane).is_some_and(|p| !p.tabs.is_empty())
    }

    pub(crate) fn tab_opt(&self, pane: usize) -> Option<&Tab> {
        let p = self.panes.get(pane)?;
        p.tabs.get(p.active)
    }

    pub(crate) fn active_tab_opt(&self) -> Option<&Tab> {
        self.tab_opt(self.active_pane)
    }

    pub(crate) fn hover_entry(&mut self, pane: usize, path: &Path, on: bool, cx: &mut Context<Self>) {
        let current = self.hovered.as_ref().is_some_and(|(p, target)| *p == pane && target == path);
        if current != on {
            self.hovered = on.then(|| (pane, path.to_owned()));
            if on {
                self.hover_epoch = self.hover_epoch.wrapping_add(1);
            }
            cx.notify();
        }
    }

    fn active_tab(&self) -> &Tab {
        self.tab(self.active_pane)
    }

    /// The tab/split layout, one line per fact: split ratio, active pane,
    /// then per pane its active tab index and each local tab's view, sort and
    /// folder (tab-separated; paths can't contain tabs in practice). Remote
    /// tabs aren't restored.
    fn session_string(&self) -> String {
        let mut out = format!(
            "ratio\t{}\nactive\t{}\npreview_w\t{}\n",
            self.split_ratio, self.active_pane, self.preview_w
        );
        if !self.has_tabs() {
            out.push_str("empty\n");
            if let Some(dir) = &self.last_closed_dir {
                out.push_str(&format!("last_closed_dir\t{}\n", dir.display()));
            }
        }
        for p in &self.panes {
            let locals: Vec<(usize, &Tab)> =
                p.tabs.iter().enumerate().filter(|(_, t)| t.remote.is_none() && !t.settings).collect();
            if locals.is_empty() {
                continue;
            }
            let active = locals.iter().position(|(i, _)| *i == p.active).unwrap_or(0);
            out.push_str(&format!("pane\t{active}\n"));
            for (_, t) in locals {
                out.push_str(&format!(
                    "tab\t{}\t{}\t{}\t{}\n",
                    view_mode_key(t.view),
                    sort_key_name(t.sort_key),
                    u8::from(t.sort_asc),
                    t.current_dir.to_string_lossy()
                ));
            }
        }
        out
    }

    /// Write session.txt if the layout changed since the last write.
    pub(crate) fn save_session(&self, cx: &mut Context<Self>) {
        if cx.global::<crate::FolioWindows>().handles.last() != Some(&self.window) {
            return;
        }
        // A window containing only remote or Settings tabs has no local
        // layout to restore. Keep the last restorable snapshot.
        if self.has_tabs() && !self.panes.iter().flat_map(|pane| &pane.tabs).any(|tab| tab.remote.is_none() && !tab.settings) {
            return;
        }
        let s = self.session_string();
        if s != cx.global::<crate::FolioWindows>().saved_session {
            if let Some(path) = config_file("session.txt") {
                if let Some(parent) = path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if fs::write(&path, &s).is_ok() {
                    cx.global_mut::<crate::FolioWindows>().saved_session = s;
                }
            }
        }
    }

    /// Reopen the tabs and split from the last run. Folders that no longer
    /// exist are dropped; returns false (leaving the default single tab) if
    /// nothing usable was saved.
    pub(crate) fn restore_session(&mut self) -> bool {
        let Some(text) = config_file("session.txt").and_then(|p| fs::read_to_string(p).ok()) else {
            return false;
        };
        let (mut ratio, mut active_pane) = (0.5f32, 0usize);
        let mut panes: Vec<Pane> = Vec::new();
        let mut empty = false;
        let mut last_closed_dir = None;
        let mut wanted_active: Vec<usize> = Vec::new();
        for line in text.lines() {
            let f: Vec<&str> = line.splitn(5, '\t').collect();
            match f.as_slice() {
                ["empty"] => empty = true,
                ["last_closed_dir", dir] => last_closed_dir = Some(PathBuf::from(dir)),
                ["ratio", v] => ratio = v.parse().unwrap_or(0.5),
                ["active", v] => active_pane = v.parse().unwrap_or(0),
                ["preview_w", v] => {
                    if let Ok(w) = v.parse::<f32>() {
                        self.preview_w = w.clamp(260.0, 1100.0);
                    }
                }
                ["pane", v] => {
                    panes.push(Pane { tabs: Vec::new(), active: 0, widths: ColumnWidths::default() });
                    wanted_active.push(v.parse().unwrap_or(0));
                }
                ["tab", view, sort, asc, path] => {
                    let dir = PathBuf::from(path);
                    let Some(p) = panes.last_mut() else { continue };
                    if !dir.is_dir() {
                        continue;
                    }
                    let mut t = Tab::new(dir);
                    t.view = view_mode_from_key(view).unwrap_or(t.view);
                    if let Some(k) = sort_key_from_name(sort) {
                        t.sort_key = k;
                        t.sort_asc = *asc == "1";
                    }
                    p.tabs.push(t);
                }
                _ => {}
            }
        }
        let mut kept = Vec::new();
        for (p, want) in panes.into_iter().zip(wanted_active) {
            if !p.tabs.is_empty() {
                let active = want.min(p.tabs.len() - 1);
                kept.push(Pane { active, ..p });
            }
        }
        kept.truncate(2);
        if empty && kept.is_empty() {
            self.last_closed_dir = last_closed_dir;
            kept.push(Pane { tabs: Vec::new(), active: 0, widths: ColumnWidths::default() });
        }
        if kept.is_empty() {
            return false;
        }
        self.active_pane = active_pane.min(kept.len() - 1);
        self.split_ratio = ratio.clamp(0.2, 0.8);
        self.panes = kept;
        true
    }

    /// The slim status bar under the panes: shortcut hint, clipboard state,
    /// and what's selected (with its size) — like Strata's footer.
    fn render_footer(&self, cx: &Context<Self>) -> AnyElement {
        let t = theme();
        let pane = self.active_pane;
        let tab = self.tab(pane);
        let total = tab.entries.len();
        let sel = tab.selection.len();
        let summary = if tab.settings {
            i18n::s().settings.to_string()
        } else if sel == 0 {
            items_label(total)
        } else {
            let dir = &tab.current_dir;
            let (mut files, mut folders, mut bytes) = (0usize, 0usize, 0u64);
            if sel <= 5000 {
                for e in tab.entries.iter() {
                    if tab.selection.contains(&e.path(dir)) {
                        if e.is_dir {
                            folders += 1;
                        } else {
                            files += 1;
                            bytes += e.size;
                        }
                    }
                }
            }
            let bytes = (bytes > 0).then(|| format_size(false, bytes));
            i18n::fmt_selected_summary(folders, files, sel, bytes.as_deref(), total)
        };
        let clip = self.clipboard.as_ref()
            .filter(|clip| clip.mode == ClipboardMode::Cut)
            .map(|clip| i18n::fmt_cut_badge(clip.paths.len()));
        div()
            .flex_none()
            .h(px(24.0))
            .px_3()
            .flex()
            .items_center()
            .gap_3()
            .border_t_1()
            .border_color(rgb(t.border))
            .bg(rgb(t.bg))
            .text_xs()
            .text_color(rgb(t.text_dim))
            .child(
                div()
                    .id("footer-help")
                    .cursor_pointer()
                    .hover(|s| s.text_color(rgb(t.text)))
                    .child(i18n::s().shortcut_footer)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.shortcut_help = Some(String::new());
                        cx.notify();
                    })),
            )
            .child(div().flex_1())
            .children(clip.map(|c| {
                div().px_1p5().rounded_full().bg(Theme::alpha(t.accent, 0x33)).text_color(rgb(t.text)).child(c)
            }))
            .child(div().text_color(rgb(t.text_muted)).child(summary))
            .into_any_element()
    }

    fn set_clipboard(&mut self, mode: ClipboardMode, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let change_count = copy_files_to_pasteboard(&paths);
        let notice = i18n::fmt_clipboard_notice(mode == ClipboardMode::Cut, paths.len());
        self.clipboard = Some(FileClipboard::new(mode, paths, change_count));
        self.set_notice(notice, cx);
        cx.notify();
    }

    fn clear_cut_clipboard(&mut self, cx: &mut Context<Self>) -> bool {
        let cleared = FileClipboard::clear_cut(&mut self.clipboard);
        if cleared {
            cx.notify();
        }
        cleared
    }

    fn is_cut_path(&self, path: &Path) -> bool {
        self.clipboard.as_ref().is_some_and(|clip| clip.is_cut_path(path))
    }

    /// Show a cloud status banner that clears itself after a few seconds.
    fn set_notice(&mut self, msg: String, cx: &mut Context<Self>) {
        self.set_notice_sticky(msg, cx);
        let gen_ = self.notice_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(6)).await;
            let _ = this.update(cx, |this, cx| {
                if this.notice_gen == gen_ {
                    this.notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Show a cloud status banner that stays until replaced (cancels any
    /// pending auto-dismiss of the previous one).
    fn set_notice_sticky(&mut self, msg: String, cx: &mut Context<Self>) {
        self.notice_gen += 1;
        if self.notice.as_deref() != Some(msg.as_str()) {
            self.notice = Some(msg);
            cx.notify();
        }
    }

    /// Quietly ask GitHub for the latest published release and, if it's newer
    /// than this build (and the user hasn't dismissed that exact version),
    /// surface the update banner. Best-effort: any failure (offline, timeout,
    /// unparseable) just leaves the banner hidden. Never blocks the UI.
    pub(crate) fn check_for_update(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let Some(tag) = cx.background_spawn(async move { fetch_latest_tag() }).await else {
                return;
            };
            // Only surface real upgrades over the running build.
            if parse_version(&tag) <= parse_version(env!("CARGO_PKG_VERSION")) {
                return;
            }
            // Respect a prior "dismiss" of this exact version so we don't nag.
            if config_string("update_skip.txt").as_deref() == Some(tag.as_str()) {
                return;
            }
            this.update(cx, |this, cx| {
                this.update = Some(UpdateStatus::Available(tag));
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Hide the update banner and remember the dismissed version so it doesn't
    /// come back on the next launch (until a still-newer release appears).
    fn dismiss_update(&mut self, cx: &mut Context<Self>) {
        if let Some(UpdateStatus::Available(ver)) = self.update.take() {
            write_config_string("update_skip.txt", &ver);
        }
        cx.notify();
    }

    /// Download the newest release, verify it's genuinely ours (notarized +
    /// signed by our Team ID), then swap the running bundle and relaunch. Kicked
    /// off by the banner's "Update" button. All network/disk work is off-thread;
    /// the actual replace happens in a tiny helper that waits for us to quit.
    fn start_self_update(&mut self, cx: &mut Context<Self>) {
        let ver = match &self.update {
            Some(UpdateStatus::Available(v)) => v.clone(),
            _ => return,
        };
        let bundle = current_app_bundle();
        let locale = i18n::locale();
        self.update = Some(UpdateStatus::Downloading(ver));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let prepared = cx
                .background_spawn(async move {
                    let bundle = bundle.ok_or_else(|| i18n::strings_for(locale).bundle_missing.to_owned())?;
                    let ready = download_and_verify_update(locale)?;
                    Ok::<_, String>((bundle, ready))
                })
                .await;
            match prepared {
                Ok((bundle, ready)) => {
                    if let Err(e) = launch_swap_and_relaunch(&bundle, &ready) {
                        ready.detach(); // unmount the dmg we couldn't hand off
                        this.update(cx, |this, cx| {
                            this.update = Some(UpdateStatus::Failed(e));
                            cx.notify();
                        })
                        .ok();
                        return;
                    }
                    // Helper is armed and waiting for us to exit; quit so it can
                    // replace the bundle and relaunch the new version.
                    let _ = cx.update(|cx| cx.quit());
                }
                Err(e) => {
                    this.update(cx, |this, cx| {
                        this.update = Some(UpdateStatus::Failed(e));
                        cx.notify();
                    })
                    .ok();
                }
            }
        })
        .detach();
    }

    /// The slim update bar shown under the titlebar (available / downloading /
    /// failed). Returns `None` when there's nothing to show.
    fn render_update_banner(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let status = self.update.clone()?;
        let t = theme();
        let bar = div()
            .flex_none()
            .w_full()
            .flex()
            .items_center()
            .gap_3()
            .px_4()
            .py_1p5()
            .bg(rgb(t.accent))
            .text_color(rgb(0xffffff))
            .text_xs();

        let bar = match status {
            UpdateStatus::Available(ver) => bar
                .child(div().child("↑").text_sm())
                .child(div().flex_1().child(i18n::fmt_update_available(&ver, env!("CARGO_PKG_VERSION"))))
                .child(
                    div()
                        .id("update-install")
                        .px_3()
                        .py_1()
                        .rounded_md()
                        .bg(rgba(0xffffff33))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgba(0xffffff55)))
                        .child(i18n::s().update)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| this.start_self_update(cx)),
                        ),
                )
                .child(
                    div()
                        .id("update-dismiss")
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(|s| s.bg(rgba(0xffffff33)))
                        .child("✕")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| this.dismiss_update(cx)),
                        ),
                ),
            UpdateStatus::Downloading(ver) => bar.child(div().child("↓").text_sm()).child(
                div()
                    .flex_1()
                    .child(i18n::fmt_downloading_update(&ver)),
            ),
            UpdateStatus::Failed(reason) => bar
                .child(div().child("⚠").text_sm())
                .child(div().flex_1().child(i18n::fmt_update_failed(&reason)))
                .child(
                    div()
                        .id("update-manual")
                        .px_3()
                        .py_1()
                        .rounded_md()
                        .bg(rgba(0xffffff33))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgba(0xffffff55)))
                        .child(i18n::s().download_manually)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                let _ = Command::new("open").arg(DMG_URL).spawn();
                                this.update = None;
                                cx.notify();
                            }),
                        ),
                )
                .child(
                    div()
                        .id("update-dismiss-failed")
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(|s| s.bg(rgba(0xffffff33)))
                        .child("✕")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.update = None;
                                cx.notify();
                            }),
                        ),
                ),
        };
        Some(bar.into_any_element())
    }

    /// Fetch the wrapper's app-badged icon, but cache it under its browsable Documents path.
    pub(crate) fn prewarm_container_icons(entries: &[crate::model::Entry], cx: &Context<Self>) {
        use crate::macos::{has_dir_icon_cached, icloud_container_for_docs, store_dir_icon};
        for target in entries.iter().filter(|e| e.is_dir).filter_map(|e| e.target.as_ref()) {
            if has_dir_icon_cached(target) {
                continue;
            }
            // Reserve the key so the full listing and Column view share this job.
            store_dir_icon(target, None);
            let target = target.clone();
            cx.spawn(async move |this, cx| {
                let source = icloud_container_for_docs(&target).unwrap_or_else(|| target.clone());
                if let Some(tiff) = icon_tiff(&source) {
                    let icon = cx.background_spawn(async move { decode_icon(&tiff) }).await;
                    store_dir_icon(&target, icon);
                    let _ = this.update(cx, |_, cx| cx.notify());
                }
            }).detach();
        }
    }

    /// Build macOS file-type icons for the current directory off the render
    /// thread, one file-type at a time, yielding between each so scrolling stays
    /// smooth. Until an icon is ready the row shows the emoji placeholder.
    pub(crate) fn prewarm_icons(&self, cx: &mut Context<Self>) {
        let mut seen: HashSet<String> = HashSet::new();
        let mut jobs: Vec<(String, PathBuf)> = Vec::new();
        for tab in self.panes.iter().filter_map(|p| p.tabs.get(p.active)) {
            Self::prewarm_container_icons(&tab.entries, cx);
        }
        ICON_CACHE.with(|cache| {
            let cache = cache.borrow();
            let mut has_dir = false;
            // Warm icons for the active tab of every visible pane.
            for tab in self.panes.iter().filter_map(|p| p.tabs.get(p.active)) {
                for entry in &tab.entries {
                    if entry.is_dir {
                        has_dir = true;
                        continue;
                    }
                    let path = entry.path(&tab.current_dir);
                    if let Some(key) = icon_key(&path) {
                        // Skip types we've already built or already queued.
                        if cache.contains_key(&key) || !seen.insert(key.clone()) {
                            continue;
                        }
                        jobs.push((key, path));
                    }
                }
            }
            // The shared generic folder icon, built once for all directories.
            if has_dir && !cache.contains_key(FOLDER_KEY) {
                jobs.push((FOLDER_KEY.to_string(), folder_dir_path()));
            }
        });
        if jobs.is_empty() {
            return;
        }

        cx.spawn(async move |this, cx| {
            for (key, path) in jobs {
                // An active icon pack overrides the macOS icon. Pack images are
                // read + decoded entirely off the main thread.
                let built = if let Some(pack_file) = pack_icon_path(&key) {
                    cx.background_spawn(async move { decode_image_file(&pack_file) })
                        .await
                } else {
                    // AppKit's icon fetch must stay on the main thread (calling it
                    // off-main can deadlock), but it's the cheap part. The heavy
                    // decode/resize runs on a background thread.
                    let tiff = icon_tiff(&path);
                    match tiff {
                        Some(t) => cx.background_spawn(async move { decode_icon(&t) }).await,
                        None => None,
                    }
                };
                if this.update(cx, |_, cx| {
                    let old = ICON_CACHE.with(|cache| cache.borrow_mut().insert(key, built));
                    crate::preview::drop_images(old.flatten(), cx);
                    cx.notify();
                }).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// The canvas: one full-width pane, or two panes split by a draggable
    /// divider, plus a right-edge drop zone (shown while dragging a tab).
    fn render_content(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut row = div().flex_1().flex().min_w_0().h_full().relative();

        if self.panes.len() == 1 {
            // After a split collapses, the survivor eases from its old width to
            // full; anchored right when the *left* pane was the one closed, so
            // it grows toward where its sibling was.
            if let Some((start_w, anchor_right)) = self.collapse_anim {
                if anchor_right {
                    row = row.justify_end();
                }
                row = row.child(
                    div()
                        .flex_none()
                        .min_w_0()
                        .h_full()
                        .child(self.render_pane(0, cx))
                        .with_animation(
                            ("split-close", self.split_epoch),
                            Animation::new(Duration::from_millis(SPLIT_ANIM_MS))
                                .with_easing(ease_out_quint()),
                            move |el, t| el.w(relative(start_w + (1.0 - start_w) * t)),
                        ),
                );
            } else {
                row = row.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(self.render_pane(0, cx)),
                );
            }
        } else {
            // On split creation the left pane eases from full width down to the
            // ratio, so the right pane slides in from the edge. Once finished
            // the animation pins at t=1, i.e. exactly `split_ratio`, which the
            // divider drag then updates live.
            let ratio = self.split_ratio;
            row = row
                .child(
                    div()
                        .flex_none()
                        .min_w_0()
                        .h_full()
                        .child(self.render_pane(0, cx))
                        .with_animation(
                            ("split-open", self.split_epoch),
                            Animation::new(Duration::from_millis(SPLIT_ANIM_MS))
                                .with_easing(ease_out_quint()),
                            move |el, t| el.w(relative(1.0 + (ratio - 1.0) * t)),
                        ),
                )
                .child(self.render_divider(cx))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(self.render_pane(1, cx)),
                );
        }

        let can_split = self.panes.len() == 1 && self.has_tabs() && cx.has_active_drag()
            && ((TAB_DRAG_LIVE.load(Ordering::Relaxed) && self.panes[0].tabs.len() > 1)
                || FOLDER_DRAG_LIVE.load(Ordering::Relaxed) || DIR_DRAG_LIVE.load(Ordering::Relaxed));
        if can_split {
            let t = theme();
            row = row.child(
                div().id("split-zone").absolute().top(px(TAB_H)).right_0().bottom_0().w(relative(0.24))
                    .occlude().flex().items_center().justify_center()
                    .bg(Theme::alpha(t.accent, 0x18)).border_l_2().border_color(Theme::alpha(t.accent, 0x66))
                    .child(div().rounded_md().px_2().py_1().bg(rgb(t.surface)).text_color(rgb(t.text))
                        .child(i18n::s().drop_to_split))
                    .drag_over::<TabDrag>(|s, _, _, _| s.bg(Theme::alpha(theme().accent, 0x33)))
                    .drag_over::<FolderDrag>(|s, _, _, _| s.bg(Theme::alpha(theme().accent, 0x33)))
                    .drag_over::<gpui::ExternalPaths>(|s, _, _, _| s.bg(Theme::alpha(theme().accent, 0x33)))
                    .on_drop(cx.listener(|this, drag: &TabDrag, _, cx| this.move_tab(*drag, 1, 0, cx)))
                    .on_drop(cx.listener(|this, drag: &FolderDrag, _, cx| this.open_folder_in_split(drag.path.clone(), cx)))
                    .on_drop(cx.listener(|this, drag: &gpui::ExternalPaths, _, cx| this.open_folders_in_split(drag.paths(), cx))),
            );
        }
        row
    }

    /// The draggable divider between two panes.
    fn render_divider(&self, cx: &Context<Self>) -> impl IntoElement {
        // Accent + slightly thicker while grabbed, so the drag feels "held".
        let dragging = self.divider_drag.is_some();
        div()
            .id("pane-divider")
            .flex_none()
            .w(px(6.0))
            .h_full()
            .flex()
            .justify_center()
            .cursor(CursorStyle::ResizeLeftRight)
            .child(
                div()
                    .w(px(if dragging { 2.0 } else { 1.0 }))
                    .h_full()
                    .bg(if dragging {
                        rgb(theme().accent)
                    } else {
                        rgb(theme().border_strong)
                    }),
            )
            .when(dragging, |s| s.bg(Theme::alpha(theme().accent, 0x22)))
            .hover(|s| s.bg(rgb(theme().hover)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                    // Double-click puts the divider back in the middle.
                    if ev.click_count >= 2 {
                        this.divider_drag = None;
                        this.split_ratio = 0.5;
                        this.save_session(cx);
                        cx.notify();
                        return;
                    }
                    // Remember where the grab started and the ratio at that
                    // moment, so the drag continues from the current size rather
                    // than snapping the divider to the cursor.
                    this.divider_drag = Some((f32::from(ev.position.x), this.split_ratio));
                    cx.notify();
                }),
            )
    }
}

impl EntityInputHandler for Folio {
    fn text_for_range(
        &mut self,
        range: std::ops::Range<usize>,
        adjusted: &mut Option<std::ops::Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let f = self.text_field()?;
        let (text, _) = self.field_state(f);
        let units: Vec<u16> = text.encode_utf16().collect();
        let (a, b) = (range.start.min(units.len()), range.end.min(units.len()));
        *adjusted = Some(a..b);
        Some(String::from_utf16_lossy(&units[a..b]))
    }

    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) -> Option<UTF16Selection> {
        let f = self.text_field()?;
        let (text, cursor) = self.field_state(f);
        let at = utf16_at(&text, cursor);
        Some(UTF16Selection { range: at..at, reversed: false })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<std::ops::Range<usize>> {
        let (f, n) = self.ime_marked?;
        if self.text_field() != Some(f) {
            return None;
        }
        let (text, cursor) = self.field_state(f);
        Some(utf16_at(&text, cursor.saturating_sub(n))..utf16_at(&text, cursor))
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.ime_marked.take(), Some((TextField::NewFile, _))) {
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<std::ops::Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(f) = self.text_field() else { return };
        let n = self.ime_replaced_chars(f, range);
        self.field_delete_before(f, n);
        self.field_insert(f, text, cx);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<std::ops::Range<usize>>,
        new_text: &str,
        _: Option<std::ops::Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(f) = self.text_field() else { return };
        let n = self.ime_replaced_chars(f, range);
        self.field_delete_before(f, n);
        self.field_insert(f, new_text, cx);
        let len = new_text.chars().count();
        self.ime_marked = (len > 0).then_some((f, len));
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _: std::ops::Range<usize>,
        element_bounds: Bounds<gpui::Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<gpui::Pixels>> {
        // Near the top of the window, where the fields live — good enough
        // for placing an IME candidate window.
        Some(Bounds { origin: element_bounds.origin + point(px(240.0), px(80.0)), size: size(px(2.0), px(18.0)) })
    }

    fn character_index_for_point(&mut self, _: gpui::Point<gpui::Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        None
    }
}

impl Render for Folio {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme();
        let title = self.active_tab_opt().map(Tab::display_label).unwrap_or_else(|| i18n::s().folio.into());
        if title != self.native_title {
            window.set_window_title(&title);
            self.native_title = title;
        }
        // Kick off any pending waterfall folder reads before rendering the tree.
        self.ensure_waterfall_loaded(cx);
        // Leaving a Settings tab (focus was inside it): hand the keyboard back
        // to the browser, or keystrokes would go nowhere.
        if !self.active_tab_opt().is_some_and(|t| t.settings) {
            if let Some(sv) = &self.settings_view {
                if sv.read(cx).focus.is_focused(window) {
                    window.focus(&self.focus);
                }
            }
        }
        if let Some(media) = &self.media {
            if self.media_target() != Some(media.path.as_path()) {
                self.media_hide();
            }
        }
        self.quick_look_sync(cx);
        // A virtualized anchor may disappear entirely from this frame's prepaint.
        self.quick_look_source.take();
        // Keep the folder watcher on whatever is now on screen.
        self.sync_watches();
        // Main row: sidebar | content (canvas) | optional inspector.
        let mut main_row = div()
            .flex()
            .flex_1()
            .min_h_0()
            .child(self.render_sidebar(cx))
            .child(self.render_content(cx));
        if let Some(inspector) = self.render_inspector(cx) {
            main_row = main_row.child(inspector);
        }

        let mut root = div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(t.bg))
            .text_color(rgb(t.text))
            .text_sm()
            // Focusable so it receives key events (Cmd+P, palette typing).
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            // Native menu-bar actions (File / View / Go menus).
            .on_action(cx.listener(|this, _: &NewTab, _, cx| {
                let p = this.active_pane;
                this.new_tab_in(p, cx);
            }))
            .on_action(cx.listener(|this, _: &NewFolder, window, cx| {
                let p = this.active_pane;
                this.new_folder(p, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseTab, _, cx| {
                let p = this.active_pane;
                let t = this.pane(p).active;
                this.close_tab(p, t, cx);
            }))
            .on_action(cx.listener(|this, _: &MoveToTrash, _, cx| {
                let p = this.active_pane;
                this.request_delete(p, cx);
            }))
            .on_action(cx.listener(|this, _: &ViewList, _, cx| {
                let p = this.active_pane;
                this.set_view(p, ViewMode::List, cx);
            }))
            .on_action(cx.listener(|this, _: &ViewIcons, _, cx| {
                let p = this.active_pane;
                this.set_view(p, ViewMode::Icons, cx);
            }))
            .on_action(cx.listener(|this, _: &ViewColumns, _, cx| {
                let p = this.active_pane;
                this.set_view(p, ViewMode::Columns, cx);
            }))
            .on_action(cx.listener(|this, _: &ViewGallery, _, cx| {
                let p = this.active_pane;
                this.set_view(p, ViewMode::Gallery, cx);
            }))
            .on_action(cx.listener(|_, _: &ToggleSidebar, _, cx| {
                let mut np = prefs();
                np.sidebar_collapsed = !np.sidebar_collapsed;
                apply_prefs(np, cx);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &GoBack, _, cx| {
                let p = this.active_pane;
                this.go_back(p, cx);
            }))
            .on_action(cx.listener(|this, _: &GoForward, _, cx| {
                let p = this.active_pane;
                this.go_forward(p, cx);
            }))
            .on_action(cx.listener(|this, _: &GoHome, _, cx| {
                this.navigate_to(home_dir(), cx);
            }))
            .on_action(cx.listener(|this, _: &GoApplications, _, cx| {
                this.navigate_to(PathBuf::from("/Applications"), cx);
            }))
            .on_action(cx.listener(|this, _: &GoComputer, _, cx| {
                this.navigate_to(PathBuf::from("/"), cx);
            }))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                if !this.palette_open {
                    this.toggle_palette(window, cx);
                }
            }))
            // Finder drags arrive as ExternalPaths, including on the first mouse move.
            .on_drag_move(cx.listener(|_, ev: &gpui::DragMoveEvent<gpui::ExternalPaths>, _, cx| {
                let has_dir = ev.drag(cx).paths().iter().any(|p| crate::fs_listing::cached_is_dir(p));
                if DIR_DRAG_LIVE.swap(has_dir, Ordering::Relaxed) != has_dir {
                    cx.notify();
                }
            }))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                if this.media_scrub.is_some() {
                    if ev.pressed_button == Some(MouseButton::Left) {
                        this.scrub_media(ev.position.x, cx);
                        return;
                    }
                    this.media_scrub = None;
                }
                let x = f32::from(ev.position.x);
                let y = f32::from(ev.position.y);
                this.update_resize(x, cx);
                this.update_scroll_drag(y, cx);
                this.update_hbar_drag(x, cx);
                this.update_preview_drag(x, cx);
                this.update_divider(x, cx);
                this.update_marquee(x, y, cx);
                this.update_drop_hover(x, y, cx);
                // Arm the native session after clearing flags from any previous drag.
                this.maybe_start_os_drag(x, y, window, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    clear_drag_flags();
                    this.media_scrub = None;
                    this.drag_candidate = None;
                    this.end_resize();
                    this.end_scroll_drag(cx);
                    this.hbar_drag = None;
                    this.preview_drag = None;
                    this.divider_drag = None;
                    this.end_marquee(cx);
                    // A native file drag ends as a synthesized mouse-up.
                    if this.drop_hover.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            // A slim titlebar strip in the app's own background color. With the
            // OS titlebar transparent, this is what shows behind the traffic
            // lights, and it keeps the content clear of them.
            .child(div().flex_none().w_full().h(px(TITLEBAR_H)).bg(rgb(t.bg)));

        // The update bar (available / downloading / failed), just under the titlebar.
        if let Some(banner) = self.render_update_banner(cx) {
            root = root.child(banner);
        }
        // SFTP error bar (connection / transfer failure).
        if let Some(err) = self.remote_error.clone() {
            root = root.child(
                div()
                    .flex_none()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_4()
                    .py_1p5()
                    .bg(rgb(0xef4444))
                    .text_color(rgb(0xffffff))
                    .child(div().flex_none().child("⚠"))
                    .child(div().flex_1().min_w_0().truncate().child(err))
                    .child(
                        div()
                            .id("sftp-err-dismiss")
                            .flex_none()
                            .px_2()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|s| s.bg(rgba(0xffffff33)))
                            .child("✕")
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.remote_error = None;
                                cx.notify();
                            })),
                    ),
            );
        }

        // Cloud sync status (neutral; clears itself).
        if let Some(msg) = self.notice.clone() {
            root = root.child(
                div()
                    .flex_none()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_4()
                    .py_1p5()
                    .bg(rgb(t.accent))
                    .text_color(rgb(0xffffff))
                    .child(div().flex_none().child("↻"))
                    .child(div().flex_1().min_w_0().truncate().child(msg)),
            );
        }

        root = root.child(main_row);
        if self.has_tabs() {
            root = root.child(self.render_footer(cx));
        }

        if let Some(panel) = self.render_jobs_panel() {
            root = root.child(panel);
        }
        // While a text field is active, take typing through macOS's text
        // input system (dead keys, accents, IMEs) instead of raw keys.
        if self.text_field().is_some() {
            let focus = self.focus.clone();
            let entity = cx.entity();
            root = root.child(
                gpui::canvas(
                    |_, _, _| {},
                    move |bounds, _, window, cx| {
                        window.handle_input(&focus, ElementInputHandler::new(bounds, entity.clone()), cx);
                    },
                )
                .absolute()
                .size_full(),
            );
        } else {
            self.ime_marked = None;
        }
        if self.palette_open {
            root = root.child(self.render_palette(cx));
        }
        if self.context_menu.is_some() {
            root = root.child(self.render_context_menu(window.viewport_size(), cx));
        }
        if let Some((p, x, y)) = self.sort_menu {
            root = root.child(self.render_sort_menu(p, x, y, cx));
        }
        if self.confirm_delete.is_some() {
            root = root.child(self.render_confirm_delete(cx));
        }
        if self.confirm_drop_move.is_some() {
            root = root.child(self.render_confirm_drop_move(cx));
        }
        if self.conflict_dialog.is_some() {
            root = root.child(self.render_conflict_dialog(cx));
        }
        if self.info_panel.is_some() {
            root = root.child(self.render_info_panel(cx));
        }
        if self.batch_rename.is_some() {
            root = root.child(self.render_batch_rename(cx));
        }
        if self.shortcut_help.is_some() {
            root = root.child(self.render_shortcut_help(cx));
        }
        if self.ssh_ask {
            root = root.child(self.render_ssh_prompt(cx));
        }
        if self.server_dialog.is_some() {
            root = root.child(self.render_server_dialog(cx));
        }
        if self.sidebar_menu.is_some() {
            root = root.child(self.render_sidebar_menu(cx));
        }
        if self.group_dialog.is_some() {
            root = root.child(self.render_group_dialog(cx));
        }
        if self.new_file_dialog.is_some() {
            root = root.child(self.render_new_file_dialog(cx));
        }
        if self.fda_prompt {
            root = root.child(self.render_fda_prompt(cx));
        }
        if prefs().show_fps {
            root = root.child(fps_overlay());
        }
        root
    }
}
