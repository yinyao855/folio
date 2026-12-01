use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};

use gpui::{ClipboardItem, Context, KeyDownEvent, prelude::*, Window};

use crate::i18n;
use crate::RECENTS_CAP;
use crate::config::{home_dir, save_last_dir, write_path_list};
use crate::fs_listing::{
    AnchorFallback, clear_column_cache, dir_sig, DirSig, fallback_anchor, FAST_LOAD_BUDGET,
    forget_column_listing, FsBatch, invalidate_path_caches, Listing, read_entries_result,
    read_entries_fast_result, recents_entries, validate_listing_caches, SHOW_HIDDEN,
};
use crate::fs_ops::unique_child;
use crate::keymap::{char_byte, next_word_boundary, prev_word_boundary};
use crate::macos::ensure_dynamic_sidebar_icons;
use crate::model::{Entry, expand_path, SortKey, Tab, ViewMode};
use crate::prefs::{apply_prefs, prefs};
use crate::sftp::{sftp_batch, sftp_list, sftp_mkdir, sftp_touch, sftp_upload};
use super::Folio;

fn include_revealed_hidden(entries: &mut Vec<Entry>, path: Option<&Path>) {
    let Some(path) = path else { return };
    let Some(name) = path.file_name() else { return };
    let name = name.to_string_lossy();
    if entries.iter().any(|entry| entry.target.is_none() && entry.name == name) {
        return;
    }
    if let Ok(metadata) = fs::metadata(path) {
        entries.push(Entry {
            name: name.into_owned(),
            is_dir: metadata.is_dir(),
            size: metadata.len(),
            modified: metadata.modified().ok(),
            created: metadata.created().ok(),
            loaded: true,
            target: None,
        });
    }
}

/// Remember Folio's last focus separately from the index the user navigates to
/// inside Quick Look. An unrelated repaint must leave the panel on that item.
pub(super) struct QuickLookFocus {
    dir: PathBuf,
    anchor: Option<PathBuf>,
    selection: HashSet<PathBuf>,
    find: Option<String>,
    sort: (SortKey, bool),
    view: ViewMode,
}

impl QuickLookFocus {
    fn from_tab(tab: &Tab) -> Self {
        Self {
            dir: tab.current_dir.clone(), anchor: tab.anchor.clone(),
            selection: tab.selection.clone(), find: tab.find_query.clone(),
            sort: (tab.sort_key, tab.sort_asc), view: tab.view,
        }
    }

    fn matches(&self, tab: &Tab) -> bool {
        self.dir == tab.current_dir && self.anchor == tab.anchor && self.selection == tab.selection
            && self.find == tab.find_query && self.sort == (tab.sort_key, tab.sort_asc)
            && self.view == tab.view
    }
}

impl Folio {

    /// Re-read a pane's current directory contents (after a create/trash).
    pub(super) fn refresh_pane(&mut self, pane: usize, cx: &mut Context<Self>) {
        clear_column_cache();
        self.reload_pane(pane, cx);
    }

    /// Load (or reload) a pane's directory without blocking the UI thread on
    /// disk I/O: a cheap pass (names + folder bit) for first paint, then a
    /// parallel stat pass that fills in sizes/dates. Both run on the background
    /// executor; a newer load (`load_gen`) makes older results drop on the floor.
    /// Re-listing the folder already shown keeps its rows up until the new ones
    /// land, so a refresh never flickers.
    pub(crate) fn reload_pane(&mut self, pane: usize, cx: &mut Context<Self>) {
        if !self.pane_has_tabs(pane) { return; }
        // Remote (SFTP) tabs load over the network on a background thread.
        if self.tab(pane).remote.is_some() {
            self.reload_remote_pane(pane, cx);
            return;
        }
        let tab = self.tab(pane);
        let dir = tab.current_dir.clone();
        let recents = tab.is_finder_recents();
        if recents { crate::macos::invalidate_finder_recents_cache(); }
        let revealed_hidden = tab.revealed_hidden.as_ref()
            .filter(|path| {
                !SHOW_HIDDEN.load(std::sync::atomic::Ordering::Relaxed)
                    && (tab.pending_reveal.as_ref() == Some(*path) || tab.anchor.as_ref() == Some(*path))
            })
            .cloned();
        ensure_dynamic_sidebar_icons(); // pick up newly-mounted volumes/cloud
        self.next_load_gen += 1;
        let gen = self.next_load_gen;
        let same_dir = self.tab(pane).listed.as_deref() == Some(dir.as_path());
        {
            let tab = self.tab_mut(pane);
            tab.load_gen = gen;
            tab.loading = true;
            tab.reload_queued = false;
        }

        let slot: Arc<(Mutex<Option<Listing>>, Condvar)> = Arc::default();
        let fast = {
            let (slot, d, revealed) = (slot.clone(), dir.clone(), revealed_hidden.clone());
            cx.background_spawn(async move {
                // Stamp the signature *before* reading so a change racing the
                // read bumps it again and the poller catches it next tick.
                let sig = if recents { None } else { dir_sig(&d) };
                // Pin this load's Spotlight snapshot across both passes, even when
                // cloud-file stats take longer than the short shared cache lifetime.
                let snapshot = recents.then(|| crate::macos::query_finder_recents(&d));
                let mut entries = match &snapshot {
                    Some(items) => items.as_ref().map(|items| recents_entries(items, false))
                        .map_err(|e| std::io::Error::new(e.kind(), e.to_string())),
                    None => read_entries_fast_result(&d),
                };
                if let Ok(rows) = &mut entries {
                    include_revealed_hidden(rows, revealed.as_deref());
                }
                *slot.0.lock().unwrap() = Some((sig, entries));
                slot.1.notify_all();
                snapshot
            })
        };
        if !same_dir {
            // A different folder: give the cheap pass a moment so local folders
            // paint in this same frame instead of flashing empty. A slow mount
            // just misses the budget and shows an empty list until it lands.
            let ready = {
                let guard = slot.0.lock().unwrap();
                let (mut guard, _) = slot.1.wait_timeout_while(guard, FAST_LOAD_BUDGET, |v| v.is_none()).unwrap();
                guard.take()
            };
            match ready {
                Some((sig, entries)) => self.finish_fast_load(pane, sig, entries, cx),
                None => {
                    let tab = self.tab_mut(pane);
                    tab.entries.clear();
                    tab.find_results.clear();
                    tab.listed = None;
                    cx.notify();
                }
            }
        }

        cx.spawn(async move |this, cx| {
            let snapshot = fast.await;
            let pending = slot.0.lock().unwrap().take(); // None = applied above
            let current = this
                .update(cx, |this, cx| {
                    if !this.load_is_current(pane, gen, &dir) {
                        return false;
                    }
                    if let Some((sig, entries)) = pending {
                        this.finish_fast_load(pane, sig, entries, cx);
                    }
                    true
                })
                .unwrap_or(false);
            if !current {
                return;
            }
            // Fill full metadata in the background, then swap it in if still current.
            let d = dir.clone();
            let full = cx.background_spawn(async move {
                let mut entries = match snapshot {
                    Some(items) => items.map(|items| recents_entries(&items, true)),
                    None => read_entries_result(&d),
                };
                if let Ok(rows) = &mut entries {
                    include_revealed_hidden(rows, revealed_hidden.as_deref());
                }
                entries
            }).await;
            let _ = this.update(cx, |this, cx| {
                if !this.load_is_current(pane, gen, &dir) {
                    return;
                }
                this.apply_listing(pane, full, true, cx);
                this.tab_mut(pane).loading = false;
                if std::mem::take(&mut this.tab_mut(pane).reload_queued) {
                    this.reload_pane(pane, cx);
                }
            });
        })
        .detach();
    }

    /// Whether load `gen` of `dir` is still the one `pane` is waiting for.
    fn load_is_current(&self, pane: usize, gen: u64, dir: &Path) -> bool {
        self.tab_opt(pane).is_some_and(|t| t.load_gen == gen && t.current_dir == dir)
    }

    /// Swap in a load's cheap (no-stat) listing along with the folder
    /// signature that was taken just before it.
    fn finish_fast_load(&mut self, pane: usize, sig: Option<DirSig>, entries: std::io::Result<Vec<Entry>>, cx: &mut Context<Self>) {
        self.tab_mut(pane).dir_sig = sig;
        self.apply_listing(pane, entries, false, cx);
    }

    /// Install a fresh listing of the pane's current folder: re-apply the sort
    /// and filter, keep the selection pointed at things that still exist, and
    /// finish any pending reveal. `full` = the stat pass (sizes/dates known).
    fn apply_listing(&mut self, pane: usize, result: std::io::Result<Vec<Entry>>, full: bool, cx: &mut Context<Self>) {
        let Ok(mut entries) = result else {
            let tab = self.tab_mut(pane);
            tab.entries.clear();
            tab.find_results.clear();
            tab.listed = None;
            cx.notify();
            return;
        };
        let tab = self.tab(pane);
        let dir = tab.current_dir.clone();
        let same_dir = tab.listed.as_deref() == Some(dir.as_path());
        // Previous display order, for the selection fallback.
        let old: Vec<PathBuf> = if same_dir && (!tab.selection.is_empty() || tab.anchor.is_some()) {
            tab.entries.iter().map(|e| e.path(&dir)).collect()
        } else {
            Vec::new()
        };
        if same_dir && !full {
            // Re-listing the folder we're showing: carry over the sizes/dates
            // we already know, so rows don't blank to "--" (or jump around in
            // a size/date sort) until the stat pass lands.
            let known: HashMap<PathBuf, &Entry> =
                self.tab(pane).entries.iter().filter(|e| e.loaded).map(|e| (e.path(&dir), e)).collect();
            for e in &mut entries {
                if let Some(k) = known.get(&e.path(&dir)).filter(|k| k.is_dir == e.is_dir) {
                    e.size = k.size;
                    e.modified = k.modified;
                    e.created = k.created;
                    e.loaded = true;
                }
            }
        }
        if full {
            validate_listing_caches(&dir, &entries);
        }
        {
            let tab = self.tab_mut(pane);
            tab.recents_order = None;
            tab.entries = entries;
            tab.listed = Some(dir.clone());
        }
        self.sort_tab(pane);
        if self.tab(pane).find_query.is_some() {
            self.recompute_find(pane);
        }
        if let Some(paths) = self.tab_mut(pane).pending_select.take() {
            let tab = self.tab_mut(pane);
            let present: HashSet<_> = tab.entries.iter().map(|e| e.path(&dir)).collect();
            let paths: Vec<_> = paths.into_iter().filter(|p| present.contains(p)).collect();
            let first = paths.first().cloned();
            tab.selection = paths.into_iter().collect();
            tab.anchor = first.clone();
            if let Some(first) = first {
                self.scroll_to_path(pane, &first, cx);
                self.focus_entry(pane, first, cx);
            }
        } else if same_dir {
            self.reselect_after_reload(pane, &old, cx);
        }
        if let Some(p) = self.tab_mut(pane).pending_reveal.take() {
            self.scroll_to_path(pane, &p, cx);
        }
        cx.notify();
        self.prewarm_icons(cx);
    }

    /// After a re-listing of the same folder: drop selected items that are
    /// gone, and if the anchor vanished move it to the nearest surviving row
    /// above it (see [`fallback_anchor`]). Only this folder's items are
    /// touched — a Column-view selection can live in a deeper folder.
    fn reselect_after_reload(&mut self, pane: usize, old: &[PathBuf], cx: &mut Context<Self>) {
        let dir = self.tab(pane).current_dir.clone();
        let tab = self.tab_mut(pane);
        if tab.selection.is_empty() && tab.anchor.is_none() {
            return;
        }
        let present: HashSet<_> = tab.entries.iter().map(|e| e.path(&dir)).collect();
        // A column selection outside this listing must survive its reload.
        for path in old {
            if !present.contains(path) {
                tab.selection.remove(path);
            }
        }
        tab.selection.retain(|p| p.parent() != Some(&dir) || present.contains(p));
        let fate = match &tab.anchor {
            Some(anchor) => fallback_anchor(old, anchor, |p| present.contains(p)),
            None => AnchorFallback::Keep,
        };
        match fate {
            AnchorFallback::Keep => {}
            AnchorFallback::Clear => tab.anchor = None,
            AnchorFallback::Move(i) => {
                let p = old[i].clone();
                if tab.selection.is_empty() {
                    tab.selection.insert(p.clone());
                }
                self.focus_entry(pane, p, cx);
            }
        }
    }

    /// Point the folder watcher at what's on screen: each pane's active local
    /// folder, plus every open column in Column view. Cheap when nothing
    /// changed (called every frame); hidden tabs aren't watched — they're
    /// re-listed when shown.
    pub(super) fn sync_watches(&mut self) {
        let Some(w) = &self.watcher else { return };
        let mut dirs: Vec<PathBuf> = Vec::new();
        for t in self.panes.iter().filter_map(|p| p.tabs.get(p.active)) {
            if t.remote.is_some() {
                continue;
            }
            if !t.is_finder_recents() {
                dirs.push(t.current_dir.clone());
            }
            if t.view == ViewMode::Columns {
                dirs.extend(t.col_chain.iter().cloned());
            }
        }
        if dirs != self.watch_dirs {
            w.set(dirs.clone());
            self.watch_dirs = dirs;
        }
    }

    /// React to a coalesced batch of filesystem changes: drop caches for the
    /// changed paths and re-list each pane / column showing an affected folder.
    pub(super) fn apply_fs_batch(&mut self, batch: FsBatch, cx: &mut Context<Self>) {
        for p in &batch.paths {
            invalidate_path_caches(p);
        }
        let mut columns_changed = false;
        for pane in 0..self.panes.len() {
            let Some(tab) = self.tab_opt(pane) else { continue };
            if tab.remote.is_some() {
                continue;
            }
            if batch.dirs.contains(&tab.current_dir) {
                forget_column_listing(&tab.current_dir.clone());
                if self.tab(pane).loading {
                    // Let the in-flight load finish, then go again.
                    self.tab_mut(pane).reload_queued = true;
                } else {
                    self.reload_pane(pane, cx);
                }
            }
            let tab = self.tab(pane);
            if tab.view == ViewMode::Columns {
                for c in tab.col_chain.iter().filter(|c| batch.dirs.contains(*c)) {
                    forget_column_listing(c);
                    columns_changed = true;
                }
            }
        }
        if columns_changed {
            cx.notify();
        }
    }

    /// Load a remote SFTP directory listing on a background thread, then swap
    /// it in if the tab is still on that path.
    fn reload_remote_pane(&mut self, pane: usize, cx: &mut Context<Self>) {
        let Some(server) = self.tab(pane).remote.clone() else {
            return;
        };
        let dir = self.tab(pane).current_dir.clone();
        let path = dir.to_string_lossy().into_owned();
        self.next_load_gen += 1;
        let gen = self.next_load_gen;
        self.tab_mut(pane).load_gen = gen;
        // Show a placeholder (empty) immediately; the listing arrives async.
        self.tab_mut(pane).entries.clear();
        cx.notify();
        let use_system = prefs().ssh_use_system;
        cx.spawn(async move |this, cx| {
            let s = server.clone();
            let p = path.clone();
            let result = cx
                .background_spawn(async move { sftp_list(&s, &p, use_system) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !this.pane_has_tabs(pane)
                    || this.tab(pane).load_gen != gen
                    || this.tab(pane).current_dir != dir
                {
                    return;
                }
                match result {
                    Ok(entries) => {
                        this.tab_mut(pane).entries = entries;
                        this.tab_mut(pane).listed = Some(dir.clone());
                        this.remote_error = None;
                        this.sort_tab(pane);
                        if this.tab(pane).find_query.is_some() {
                            this.recompute_find(pane);
                        }
                        this.prewarm_icons(cx);
                    }
                    Err(e) => {
                        this.tab_mut(pane).entries.clear();
                        this.remote_error = Some(e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Run a remote operation off-thread, then reload the pane (or show the
    /// error). The closure captures the server + parameters it needs.
    pub(super) fn run_remote<F>(&mut self, pane: usize, op: F, cx: &mut Context<Self>)
    where
        F: FnOnce() -> Result<(), String> + Send + 'static,
    {
        cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async move { op() }).await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.remote_error = None;
                        if this.pane_has_tabs(pane) {
                            this.reload_pane(pane, cx);
                        }
                    }
                    Err(e) => {
                        this.remote_error = Some(e);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// A unique child name in a remote dir, computed from the current listing.
    fn unique_remote_name(&self, pane: usize, base: &str) -> String {
        let names: Vec<String> = self.tab(pane).entries.iter().map(|e| e.name.clone()).collect();
        if !names.iter().any(|n| n == base) {
            return base.to_string();
        }
        for i in 2..1000 {
            let cand = format!("{base} {i}");
            if !names.iter().any(|n| n == &cand) {
                return cand;
            }
        }
        base.to_string()
    }

    /// Make a new folder (or empty file) on the remote server; the new item is
    /// selected when the listing refreshes (press Enter to rename it).
    pub(super) fn new_remote_item(&mut self, pane: usize, is_dir: bool, cx: &mut Context<Self>) {
        let Some(server) = self.tab(pane).remote.clone() else {
            return;
        };
        let base = if is_dir { i18n::s().untitled_folder } else { i18n::s().untitled_file };
        let name = self.unique_remote_name(pane, base);
        let scroll = self.tab(pane).scroll_handle.clone();
        let path = self.tab(pane).current_dir.join(&name);
        let remote_path = path.to_string_lossy().into_owned();
        let use_system = prefs().ssh_use_system;
        cx.spawn(async move |this, cx| {
            let s = server.clone();
            let rp = remote_path.clone();
            let r = cx
                .background_spawn(async move {
                    if is_dir {
                        sftp_mkdir(&s, &rp, use_system)
                    } else {
                        sftp_touch(&s, &rp, use_system)
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.tab_opt(pane).is_none_or(|tab| {
                    !std::rc::Rc::ptr_eq(&tab.scroll_handle.0, &scroll.0) || path.parent() != Some(&tab.current_dir)
                }) {
                    return;
                }
                match r {
                    Ok(()) => {
                        this.remote_error = None;
                        this.tab_mut(pane).selection = std::iter::once(path.clone()).collect();
                        this.tab_mut(pane).anchor = Some(path);
                        this.reload_pane(pane, cx);
                    }
                    Err(e) => {
                        this.remote_error = Some(e);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Upload local file(s) into a remote directory on `pane`.
    pub(super) fn upload_to_remote(&mut self, pane: usize, remote_dir: PathBuf, locals: Vec<PathBuf>, cx: &mut Context<Self>) {
        let Some(server) = self.tab(pane).remote.clone() else {
            return;
        };
        let dir = remote_dir.to_string_lossy().into_owned();
        let use_system = prefs().ssh_use_system;
        self.run_remote(
            pane,
            move || {
                for local in &locals {
                    sftp_upload(&server, local, &dir, use_system)?;
                }
                Ok(())
            },
            cx,
        );
    }

    /// Re-apply this tab's sort criterion to its entries.
    fn sort_tab(&mut self, pane: usize) {
        self.tab_mut(pane).resort();
    }

    /// Flip the global "Group by Kind" preference and re-sort every tab.
    pub(super) fn toggle_group_by_kind(&mut self, cx: &mut Context<Self>) {
        let mut np = prefs();
        np.group_by_kind = !np.group_by_kind;
        apply_prefs(np, cx);
        for pane in self.panes.iter_mut() {
            for tab in pane.tabs.iter_mut() {
                tab.resort();
            }
        }
        cx.notify();
    }

    /// Set the sort criterion (clicking the same column toggles direction).
    pub(crate) fn set_sort(&mut self, pane: usize, key: SortKey, cx: &mut Context<Self>) {
        {
            let tab = self.tab_mut(pane);
            if tab.sort_key == key && key != SortKey::None {
                tab.sort_asc = !tab.sort_asc;
            } else {
                tab.sort_key = key;
                tab.sort_asc = true;
            }
        }
        self.sort_tab(pane);
        if self.tab(pane).find_query.is_some() {
            self.recompute_find(pane);
        }
        cx.notify();
    }

    /// Switch how a pane displays its items.
    pub(super) fn set_view(&mut self, pane: usize, mode: ViewMode, cx: &mut Context<Self>) {
        if !self.pane_has_tabs(pane) { return; }
        self.active_pane = pane;
        let left_gallery = self.tab(pane).view == ViewMode::Gallery && mode != ViewMode::Gallery;
        self.tab_mut(pane).view = mode;
        if left_gallery {
            self.trim_gallery_if_unused(cx);
        }
        // Gallery needs a focused item + its preview to show something at once.
        if mode == ViewMode::Gallery {
            let sel = self.tab(pane).anchor.clone().or_else(|| {
                let dir = self.tab(pane).current_dir.clone();
                self.tab(pane)
                    .entries
                    .iter()
                    .find(|e| !e.is_dir)
                    .map(|e| e.path(&dir))
            });
            if let Some(p) = sel {
                self.scroll_to_path(pane, &p, cx);
                if self.tab(pane).remote.is_some() {
                    self.focus_entry(pane, p, cx);
                } else {
                    self.tab_mut(pane).anchor = Some(p.clone());
                    self.ensure_gallery_preview(p, cx);
                }
            }
        }
        cx.notify();
    }

    /// Scroll an item into view in `pane`, select it, and make it the focused
    /// entry (inspector target / rename target).
    /// Open a folder (or a file's folder, with the file selected) that came
    /// from outside the app, in a new tab of the active pane — unless that
    /// pane is already showing it.
    pub(crate) fn open_external(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let is_dir = path.is_dir();
        let dir = if is_dir { path.clone() } else { path.parent().map(Path::to_path_buf).unwrap_or_else(home_dir) };
        let pane = self.active_pane.min(self.panes.len() - 1);
        if self.tab_opt(pane).is_none_or(|t| t.current_dir != dir || t.remote.is_some() || t.settings) {
            self.open_folder_tab_at(pane, usize::MAX, dir, cx);
        }
        if !is_dir {
            self.reveal_in_pane(pane, path, cx);
        }
        cx.notify();
    }

    pub(super) fn reveal_in_pane(&mut self, pane: usize, path: PathBuf, cx: &mut Context<Self>) {
        if !self.scroll_to_path(pane, &path, cx) {
            // Not listed yet (the folder is still re-reading): scroll once it is.
            self.tab_mut(pane).pending_reveal = Some(path.clone());
        }
        self.tab_mut(pane).selection = std::iter::once(path.clone()).collect();
        self.focus_entry(pane, path, cx);
    }

    /// Scroll `path` to the middle of the pane's list. `false` if it isn't in
    /// the current listing.
    fn scroll_to_path(&mut self, pane: usize, path: &Path, cx: &mut Context<Self>) -> bool {
        let paths = self.display_paths(pane);
        if let Some(ix) = paths.iter().position(|p| p == path) {
            self.scroll_to_display_index(pane, ix, cx);
            return true;
        }
        false
    }

    fn quick_look_items(&self, pane: usize, cx: &Context<Self>) -> (Vec<PathBuf>, usize) {
        let tab = self.tab(pane);
        if tab.remote.is_some() || tab.settings {
            return (Vec::new(), 0);
        }
        tab.preview_items(|| if tab.view == ViewMode::Columns && tab.find_query.is_none() {
            let mut paths = Vec::new();
            for dir in std::iter::once(&tab.current_dir).chain(&tab.col_chain) {
                paths.extend(self.pane_column_entries(pane, dir, cx).iter().map(|entry| entry.path(dir)));
            }
            paths
        } else {
            self.display_paths(pane)
        })
    }

    pub(super) fn quick_look(&mut self, pane: usize, window: &Window, cx: &mut Context<Self>) {
        use crate::macos::quick_look::{close_if_visible, QuickLook};
        if close_if_visible() {
            return;
        }
        let (items, index) = self.quick_look_items(pane, cx);
        if items.is_empty() {
            return;
        }
        if self.quick_look_panel.is_none() {
            use futures::{channel::mpsc, StreamExt};
            let (arrows, mut receiver) = mpsc::unbounded();
            let task = cx.spawn(async move |this, cx| {
                while let Some((dx, dy)) = receiver.next().await {
                    if this.update(cx, |this, cx| {
                        if this.active_tab_opt().is_some_and(|t| !t.settings && t.remote.is_none()) {
                            this.kb_pivot = None;
                            this.hovered = None;
                            this.arrow_move(this.active_pane, dx, dy, cx);
                            cx.notify();
                        }
                    }).is_err() {
                        break;
                    }
                }
            });
            self.quick_look_panel = QuickLook::attach(window, self.quick_look_source.clone(), arrows, task);
        }
        if let Some(panel) = &self.quick_look_panel {
            self.quick_look_focus = Some(QuickLookFocus::from_tab(self.tab(pane)));
            panel.show(items, index);
            if !self.inspector_closed {
                self.inspector_closed = true;
                self.inspector_did_close(cx);
                cx.notify();
            }
        }
    }

    pub(super) fn quick_look_sync(&mut self, cx: &Context<Self>) {
        let Some(panel) = &self.quick_look_panel else { return };
        if !panel.is_visible() { return; }
        let Some(tab) = self.active_tab_opt().filter(|t| !t.settings && t.remote.is_none()) else {
            panel.sync(Vec::new(), 0);
            return;
        };
        if self.quick_look_focus.as_ref().is_some_and(|focus| focus.matches(tab)) { return; }
        let focus = QuickLookFocus::from_tab(tab);
        let (items, index) = self.quick_look_items(self.active_pane, cx);
        if items.is_empty() && tab.loading { return; }
        panel.sync(items, index);
        self.quick_look_focus = Some(focus);
    }

    pub(super) fn open_path(&mut self, pane: usize, path: PathBuf, is_dir: bool, cx: &mut Context<Self>) {
        // App bundles are directories, but double-clicking one should *launch*
        // it like Finder — browse inside via right-click → Show Package Contents.
        let is_app = is_dir && path.extension().is_some_and(|e| e == "app");
        let recent_package = self.tab(pane).is_finder_recents() && crate::fs_listing::is_macos_package(&path);
        if is_dir && !is_app && !recent_package {
            self.navigate_in(pane, path, cx);
        } else if !is_app && self.tab(pane).remote.is_some() {
            // Remote file → download to ~/Downloads, then open it.
            self.download_remote(pane, path, None, true, cx);
        } else {
            let _ = Command::new("open").arg(&path).spawn();
        }
    }

    /// Download a remote file to a local directory (default: ~/Downloads) on a
    /// background thread; optionally `open` it when finished.
    pub(super) fn download_remote(
        &mut self,
        pane: usize,
        remote_path: PathBuf,
        dest_dir: Option<PathBuf>,
        open_after: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(server) = self.tab(pane).remote.clone() else {
            return;
        };
        let name = remote_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "download".into());
        let dest_dir = dest_dir.unwrap_or_else(|| home_dir().join("Downloads"));
        if crate::macos::is_finder_recents(&dest_dir) { return; }
        let local = unique_child(&dest_dir, &name);
        let remote = remote_path.to_string_lossy().into_owned();
        let use_system = prefs().ssh_use_system;
        cx.spawn(async move |this, cx| {
            let s = server.clone();
            let r = remote.clone();
            let l = local.clone();
            let result = cx
                .background_spawn(async move {
                    let _ = fs::create_dir_all(l.parent().unwrap_or(&l));
                    // sftp `get "remote" "local"`.
                    let script = format!(
                        "get \"{}\" \"{}\"",
                        r.replace('"', ""),
                        l.to_string_lossy().replace('"', "")
                    );
                    sftp_batch(&s, &script, use_system).map(|_| l)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(local) => {
                        this.remote_error = None;
                        if open_after {
                            let _ = Command::new("open").arg(&local).spawn();
                        }
                    }
                    Err(e) => this.remote_error = Some(i18n::fmt_download_failed(&e)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Load `dir` as a pane's current directory: re-read contents, update the
    /// breadcrumb's deepest-tail, record it as most-recent, and persist. Does
    /// NOT touch back/forward history (callers manage that).
    fn load_dir_in(&mut self, pane: usize, dir: PathBuf, cx: &mut Context<Self>) {
        self.rename = None;
        clear_column_cache();
        {
            let tab = self.tab_mut(pane);
            // Keep the grayed-out forward tail in the breadcrumb when moving to an
            // ancestor of where we were; otherwise the tail resets to here.
            let keep = tab.deepest.as_ref().is_some_and(|d| d.starts_with(&dir));
            if !keep {
                tab.deepest = Some(dir.clone());
            }
            tab.current_dir = dir.clone();
            tab.editing_path = None;
            tab.find_query = None;
            tab.find_results.clear();
            tab.content_hits = None;
            tab.content_for = None;
            tab.selection.clear();
            tab.anchor = None;
            tab.pending_reveal = None;
            tab.revealed_hidden = None;
            tab.pending_select = None;
            tab.col_chain.clear();
            tab.col_active = 0;
            tab.gallery_start = 0;
        }
        // Recents / last-dir are for local browsing only — a remote path would
        // be treated as a (missing) local folder on next launch.
        if self.tab(pane).remote.is_none() {
            save_last_dir(&dir);
            let history = cx.global_mut::<crate::FolderHistory>();
            history.visits.record(&dir); // palette frecency
            if !crate::macos::is_finder_recents(&dir) {
                history.recents.retain(|p| p != &dir);
                history.recents.insert(0, dir);
                history.recents.truncate(RECENTS_CAP);
                write_path_list("recents.txt", &history.recents);
                crate::refresh_dock_menu(cx);
            }
        }

        // Fast first paint + background metadata fill.
        self.reload_pane(pane, cx);
    }

    /// Navigate a pane into `dir` if it is a directory. New navigation truncates
    /// any forward history, then appends `dir` as the new tip.
    pub(crate) fn navigate_in(&mut self, pane: usize, dir: PathBuf, cx: &mut Context<Self>) {
        if dir == self.tab(pane).current_dir {
            return;
        }
        // Local dirs are validated with a stat; remote dirs come from a listing
        // (we can't stat them locally), so trust the caller.
        if self.tab(pane).remote.is_none() && !dir.is_dir() {
            return;
        }
        self.active_pane = pane;
        let tab = self.tab_mut(pane);
        tab.history.truncate(tab.hist_pos + 1);
        tab.history.push(dir.clone());
        tab.hist_pos = tab.history.len() - 1;
        self.load_dir_in(pane, dir, cx);
    }

    /// Navigate the active pane (used by the palette).
    pub(crate) fn navigate_to(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        if self.has_tabs() {
            self.navigate_in(self.active_pane, dir, cx);
        } else {
            self.open_folder_tab_at(0, 0, dir, cx);
        }
    }

    /// Go to the previous directory in a pane's history (the back arrow).
    pub(super) fn go_back(&mut self, pane: usize, cx: &mut Context<Self>) {
        if !self.pane_has_tabs(pane) { return; }
        self.active_pane = pane;
        let tab = self.tab_mut(pane);
        if tab.hist_pos == 0 {
            return;
        }
        tab.hist_pos -= 1;
        let dir = tab.history[tab.hist_pos].clone();
        self.load_dir_in(pane, dir, cx);
    }

    /// Go to the next directory in a pane's history (the forward arrow).
    pub(super) fn go_forward(&mut self, pane: usize, cx: &mut Context<Self>) {
        if !self.pane_has_tabs(pane) { return; }
        self.active_pane = pane;
        let tab = self.tab_mut(pane);
        if tab.hist_pos + 1 >= tab.history.len() {
            return;
        }
        tab.hist_pos += 1;
        let dir = tab.history[tab.hist_pos].clone();
        self.load_dir_in(pane, dir, cx);
    }

    /// Enter path-edit mode for a pane: the bar becomes an editable text field.
    pub(super) fn begin_path_edit(&mut self, pane: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.active_pane = pane;
        let text = self.tab(pane).current_dir.display().to_string();
        let end = text.chars().count();
        let tab = self.tab_mut(pane);
        tab.editing_path = Some(text);
        tab.path_cursor = end;
        tab.path_anchor = None;
        window.focus(&self.focus);
        cx.notify();
    }

    /// The path editor's selection as a sorted `(start, end)` char range.
    pub(super) fn path_sel(&self, pane: usize) -> Option<(usize, usize)> {
        let tab = self.tab(pane);
        match tab.path_anchor {
            Some(a) if a != tab.path_cursor => {
                Some((a.min(tab.path_cursor), a.max(tab.path_cursor)))
            }
            _ => None,
        }
    }

    /// Delete the path editor's selected range (if any), placing the cursor at
    /// its start. Returns true when something was removed. Clears the anchor.
    pub(super) fn path_delete_sel(&mut self, pane: usize) -> bool {
        if let Some((lo, hi)) = self.path_sel(pane) {
            let tab = self.tab_mut(pane);
            if let Some(s) = tab.editing_path.as_mut() {
                let (bl, bh) = (char_byte(s, lo), char_byte(s, hi));
                s.replace_range(bl..bh, "");
            }
            tab.path_cursor = lo;
            tab.path_anchor = None;
            true
        } else {
            self.tab_mut(pane).path_anchor = None;
            false
        }
    }

    /// Insert `s` at the path cursor, replacing any selection first.
    pub(super) fn path_insert(&mut self, pane: usize, s: &str) {
        self.path_delete_sel(pane);
        let tab = self.tab_mut(pane);
        if let Some(buf) = tab.editing_path.as_mut() {
            let b = char_byte(buf, tab.path_cursor);
            buf.insert_str(b, s);
            tab.path_cursor += s.chars().count();
        }
    }

    /// Move (or extend) the path text cursor. `word` jumps by word, `select`
    /// extends the selection (Option+Shift selects a word at a time).
    fn path_move_h(&mut self, pane: usize, left: bool, word: bool, select: bool) {
        let tab = self.tab(pane);
        let Some(s) = tab.editing_path.clone() else {
            return;
        };
        let end = s.chars().count();
        let cursor = tab.path_cursor.min(end);
        let target = match (left, word) {
            (true, true) => prev_word_boundary(&s, cursor),
            (true, false) => cursor.saturating_sub(1),
            (false, true) => next_word_boundary(&s, cursor),
            (false, false) => (cursor + 1).min(end),
        };
        let sel = self.path_sel(pane);
        let tab = self.tab_mut(pane);
        if select {
            if tab.path_anchor.is_none() {
                tab.path_anchor = Some(cursor);
            }
            tab.path_cursor = target;
            if tab.path_anchor == Some(target) {
                tab.path_anchor = None;
            }
        } else if let Some((lo, hi)) = sel {
            tab.path_cursor = if word {
                target
            } else if left {
                lo
            } else {
                hi
            };
            tab.path_anchor = None;
        } else {
            tab.path_cursor = target;
            tab.path_anchor = None;
        }
    }

    /// Keystrokes while the path bar is being edited (acts on the active pane).
    pub(super) fn handle_path_edit_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let cmd = ks.modifiers.platform;
        let alt = ks.modifiers.alt;
        let shift = ks.modifiers.shift;
        let pane = self.active_pane;
        match ks.key.as_str() {
            "escape" => {
                self.tab_mut(pane).editing_path = None;
                cx.notify();
            }
            "enter" => {
                if let Some(text) = self.tab_mut(pane).editing_path.take() {
                    let path = expand_path(text.trim());
                    if path.is_dir() {
                        self.navigate_in(pane, path, cx);
                    }
                }
                cx.notify();
            }
            // Cmd+Left/Right jump to start/end (extending with Shift); otherwise
            // Left/Right move by char, Option by word, Shift extends selection.
            "left" => {
                if cmd {
                    let tab = self.tab_mut(pane);
                    if shift && tab.path_anchor.is_none() {
                        tab.path_anchor = Some(tab.path_cursor);
                    }
                    tab.path_cursor = 0;
                    if !shift {
                        tab.path_anchor = None;
                    }
                } else {
                    self.path_move_h(pane, true, alt, shift);
                }
                cx.notify();
            }
            "right" => {
                if cmd {
                    let end = self
                        .tab(pane)
                        .editing_path
                        .as_ref()
                        .map_or(0, |s| s.chars().count());
                    let tab = self.tab_mut(pane);
                    if shift && tab.path_anchor.is_none() {
                        tab.path_anchor = Some(tab.path_cursor);
                    }
                    tab.path_cursor = end;
                    if !shift {
                        tab.path_anchor = None;
                    }
                } else {
                    self.path_move_h(pane, false, alt, shift);
                }
                cx.notify();
            }
            "a" if cmd => {
                let end = self
                    .tab(pane)
                    .editing_path
                    .as_ref()
                    .map_or(0, |s| s.chars().count());
                let tab = self.tab_mut(pane);
                if end == 0 {
                    tab.path_anchor = None;
                } else {
                    tab.path_anchor = Some(0);
                    tab.path_cursor = end;
                }
                cx.notify();
            }
            "backspace" => {
                if !self.path_delete_sel(pane) {
                    let tab = self.tab_mut(pane);
                    if tab.path_cursor > 0 {
                        if let Some(s) = tab.editing_path.as_mut() {
                            let start = char_byte(s, tab.path_cursor - 1);
                            let stop = char_byte(s, tab.path_cursor);
                            s.replace_range(start..stop, "");
                        }
                        tab.path_cursor -= 1;
                    }
                }
                cx.notify();
            }
            "c" if cmd => {
                // Copy the selection if there is one, else the whole path.
                let text = match self.path_sel(pane) {
                    Some((lo, hi)) => self.tab(pane).editing_path.as_ref().map(|s| {
                        s[char_byte(s, lo)..char_byte(s, hi)].to_string()
                    }),
                    None => self.tab(pane).editing_path.clone(),
                };
                if let Some(text) = text {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }
            "v" if cmd => {
                if let Some(t) = cx.read_from_clipboard().and_then(|i| i.text()) {
                    self.path_insert(pane, t.trim());
                    cx.notify();
                }
            }
            // Characters arrive via the text input handler for dead keys and IME.
            _ => {}
        }
    }
}
