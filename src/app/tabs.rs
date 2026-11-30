use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, ClickEvent, Context, div, point, prelude::*, px, rgb, ScrollStrategy, Window,
};

use crate::config::home_dir;
use crate::fs_listing::column_entries;
use crate::macos::{mq_log, ns_view_ptr, start_os_file_drag};
use crate::model::{
    Column, ColumnWidths, Entry, Pane, Resize, ROW_H, RowRef, SCROLLBAR_FADE, SCROLLBAR_LINGER,
    clear_drag_flags, DIR_DRAG_LIVE, FOLDER_DRAG_LIVE, ScrollDrag, Tab, TAB_DRAG_LIVE, TAB_H, TITLEBAR_H, TabDrag, ViewMode,
};
use crate::prefs::prefs;
use crate::settings::Settings;
use crate::sftp::{sftp_home, SftpServer};
use crate::theme::{Theme, theme};
use super::Folio;


impl Folio {

    /// Current scrolled distance from the top, in pixels.
    pub(super) fn current_scrolled(&self, pane: usize) -> f32 {
        let state = self.tab(pane).scroll_handle.0.borrow();
        (-(f64::from(state.base_handle.offset().y) as f32)).max(0.0)
    }

    pub(super) fn begin_scroll_drag(&mut self, pane: usize, y: f32) {
        self.scroll_drag = Some(ScrollDrag {
            pane,
            start_y: y,
            start_scrolled: self.current_scrolled(pane),
        });
    }

    pub(super) fn update_scroll_drag(&mut self, y: f32, cx: &mut Context<Self>) {
        let Some(drag) = self.scroll_drag else {
            return;
        };
        if !self.pane_has_tabs(drag.pane) {
            return;
        }
        let state = self.tab(drag.pane).scroll_handle.0.borrow();
        let base = &state.base_handle;
        let viewport = f64::from(base.bounds().size.height) as f32;
        let max = f64::from(base.max_offset().height) as f32;
        if viewport <= 1.0 || max <= 1.0 {
            return;
        }
        let content = viewport + max;
        let thumb_h = (viewport * viewport / content).clamp(28.0, viewport);
        let travel = (viewport - thumb_h).max(1.0);
        // Thumb moves `delta` px; scale that to content-scroll distance.
        let delta = y - drag.start_y;
        let new_scrolled = (drag.start_scrolled + delta * (max / travel)).clamp(0.0, max);
        let x = base.offset().x;
        base.set_offset(point(x, px(-new_scrolled)));
        drop(state);
        cx.notify();
    }

    pub(super) fn end_scroll_drag(&mut self, cx: &mut Context<Self>) {
        // Releasing the thumb counts as the last scroll: starts the fade timer.
        if let Some(drag) = self.scroll_drag.take() {
            if self.pane_has_tabs(drag.pane) {
                self.mark_scrolled(drag.pane, cx);
            }
        }
    }

    /// Extend the selection from the pivot to `delta` rows away (⇧-arrows,
    /// ⇧Home/End, ⇧PgUp/PgDn) in List/Icons/Gallery.
    pub(super) fn extend_selection(&mut self, pane: usize, delta: i32, cx: &mut Context<Self>) {
        let paths = self.display_paths(pane);
        if paths.is_empty() {
            return;
        }
        let cur = self.tab(pane).anchor.as_ref().and_then(|a| paths.iter().position(|p| p == a));
        let pivot = match &self.kb_pivot {
            Some((p, item)) if *p == pane => paths.iter().position(|x| x == item),
            _ => None,
        }
        .or(cur)
        .unwrap_or(0);
        self.kb_pivot = Some((pane, paths[pivot].clone()));
        let ni = (cur.unwrap_or(pivot) as i32 + delta).clamp(0, paths.len() as i32 - 1) as usize;
        let (lo, hi) = (pivot.min(ni), pivot.max(ni));
        let target = paths[ni].clone();
        {
            let tab = self.tab_mut(pane);
            tab.selection = paths[lo..=hi].iter().cloned().collect();
        }
        let offset = usize::from(
            self.tab(pane).find_query.is_none() && prefs().show_parent && self.tab(pane).parent_dir().is_some(),
        );
        let item = match self.tab(pane).view {
            ViewMode::Icons => ni / self.icon_cols(pane),
            _ => self.tab(pane).entry_row(ni) + offset,
        };
        self.tab(pane).scroll_handle.scroll_to_item(item, ScrollStrategy::Center);
        self.mark_scrolled(pane, cx);
        self.focus_entry(pane, target, cx);
        // focus_entry set the anchor; keep the range we just built.
        cx.notify();
    }

    /// Rows that fit in a pane's list viewport (for PgUp / PgDn).
    pub(super) fn page_rows(&self, pane: usize) -> i32 {
        let st = self.tab(pane).scroll_handle.0.borrow();
        let h = f32::from(st.base_handle.bounds().size.height);
        let per = if self.tab(pane).view == ViewMode::Icons { 108.0 } else { ROW_H };
        let rows = ((h / per).floor() as i32 - 1).max(1);
        if self.tab(pane).view == ViewMode::Icons {
            rows * self.icon_cols(pane) as i32
        } else {
            rows
        }
    }

    /// Start a header drag. Widths start from what's on screen (the fitted
    /// layout), so a squeezed column doesn't jump to its preference. Name's
    /// edge moves the boundary with the next visible column instead.
    pub(crate) fn begin_resize(&mut self, pane: usize, col: Column, x: f32) {
        let f = self.fitted_widths(pane);
        let order = [Column::Kind, Column::Date, Column::Size];
        // The next column to the right of `col`.
        let next = |after: Column| order.into_iter().skip_while(|c| *c != after).nth(1);
        let resize = match col {
            // Name has no width of its own (it fills): its edge shrinks/grows
            // the next column instead.
            Column::Name => Resize { pane, col: Column::Kind, start_x: x, start_w: f.get(Column::Kind), sign: -1.0, partner: None },
            c => Resize {
                pane,
                col: c,
                start_x: x,
                start_w: f.get(c),
                sign: 1.0,
                // The last column's edge is the pane edge: widen it leftward.
                partner: next(c).map(|n| (n, f.get(n))),
            },
        };
        let last = resize.col == Column::Size || (resize.partner.is_none() && col != Column::Name);
        self.resize = Some(if last && col != Column::Name { Resize { sign: -1.0, ..resize } } else { resize });
    }

    pub(super) fn update_resize(&mut self, x: f32, cx: &mut Context<Self>) {
        if let Some(resize) = self.resize {
            if !self.pane_has_tabs(resize.pane) {
                return;
            }
            let dx = x - resize.start_x;
            let widths = &mut self.panes[resize.pane].widths;
            widths.set(resize.col, resize.start_w + resize.sign * dx);
            if let Some((p, w)) = resize.partner {
                widths.set(p, w - dx);
            }
            cx.notify();
        }
    }

    /// The List-view column widths as laid out in this pane right now.
    pub(super) fn fitted_widths(&self, pane: usize) -> ColumnWidths {
        let vw = f64::from(self.tab(pane).h_scroll.bounds().size.width) as f32;
        // Rows are padded px_3 on both sides.
        self.pane(pane).widths.fit(vw - 24.0)
    }

    pub(super) fn end_resize(&mut self) {
        self.resize = None;
    }

    // ----- tabs & split panes -----

    /// Record that the split just collapsed so the surviving pane animates out
    /// of its old footprint. `removed_left` = the removed pane was the left one
    /// (the survivor grows leftward from the right edge). Call after removing
    /// the pane but *before* resetting `split_ratio`.
    fn begin_collapse_anim(&mut self, removed_left: bool) {
        let survivor_w = if removed_left {
            1.0 - self.split_ratio
        } else {
            self.split_ratio
        };
        self.collapse_anim = Some((survivor_w, removed_left));
        self.split_epoch += 1;
    }

    /// Record scroll activity on a pane's list (keeps its overlay scrollbar
    /// visible) and make sure a low-rate ticker is alive to repaint once the
    /// fade-out is due — without it the thumb would linger until the next
    /// unrelated repaint.
    pub(super) fn mark_scrolled(&mut self, pane: usize, cx: &mut Context<Self>) {
        {
            let tab = self.tab_mut(pane);
            tab.last_scroll = Instant::now();
            tab.scroll_epoch += 1;
        }
        if self.fade_ticker {
            return;
        }
        self.fade_ticker = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let all_faded = this.update(cx, |this, cx| {
                    cx.notify();
                    let done = this.panes.iter().flat_map(|p| p.tabs.iter()).all(|t| {
                        t.last_scroll.elapsed().as_secs_f32() > SCROLLBAR_LINGER + SCROLLBAR_FADE
                    });
                    if done {
                        this.fade_ticker = false;
                    }
                    done
                });
                match all_faded {
                    Ok(false) => {}
                    _ => break,
                }
            }
        })
        .detach();
    }

    /// Open a new tab in `pane`, starting in that pane's current directory.
    pub(super) fn new_tab_in(&mut self, pane: usize, cx: &mut Context<Self>) {
        let dir = self.tab_opt(pane).map(|tab| tab.current_dir.clone())
            .or_else(|| self.last_closed_dir.clone().filter(|dir| dir.is_dir()))
            .unwrap_or_else(home_dir);
        self.open_folder_tab_at(pane, usize::MAX, dir, cx);
    }

    pub(super) fn open_folder_tab_at(&mut self, pane: usize, index: usize, dir: PathBuf, cx: &mut Context<Self>) {
        self.open_folder_tabs(pane, index, vec![dir], cx);
    }

    pub(super) fn open_external_folders_as_tabs(&mut self, pane: usize, index: usize, paths: &[PathBuf], cx: &mut Context<Self>) {
        let dirs = paths.iter().filter(|p| p.is_dir()).cloned().collect();
        self.open_folder_tabs(pane, index, dirs, cx);
    }

    fn open_folder_tabs(&mut self, pane: usize, index: usize, dirs: Vec<PathBuf>, cx: &mut Context<Self>) {
        clear_drag_flags();
        self.drop_hover = None;
        let Some(p) = self.panes.get_mut(pane) else { return };
        if dirs.is_empty() { return; }
        p.insert_folders(index, dirs);
        self.active_pane = pane;
        self.save_session();
        self.reload_pane(pane, cx);
    }

    pub(super) fn open_folder_in_split(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        self.split_folder_tabs(vec![dir], cx);
    }

    pub(super) fn open_folders_in_split(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        let dirs = paths.iter().filter(|p| p.is_dir()).cloned().collect();
        self.split_folder_tabs(dirs, cx);
    }

    fn split_folder_tabs(&mut self, dirs: Vec<PathBuf>, cx: &mut Context<Self>) {
        clear_drag_flags();
        self.drop_hover = None;
        let previous = self.panes.len();
        let Some(pane) = Pane::split_folders(&mut self.panes, dirs) else { return };
        if previous < self.panes.len() {
            self.split_ratio = 0.5;
            self.split_epoch += 1;
            self.collapse_anim = None;
        }
        self.active_pane = pane;
        self.save_session();
        self.reload_pane(pane, cx);
    }

    /// Connect to a saved SFTP server: open a new tab, resolve the remote home
    /// directory in the background, and browse it. Errors surface in the banner.
    pub(crate) fn connect_sftp(&mut self, server: SftpServer, cx: &mut Context<Self>) {
        // Open a placeholder remote tab in the active pane immediately.
        let pane = self.active_pane;
        let mut tab = Tab::new(home_dir()); // temporary local dir; replaced below
        tab.remote = Some(server.clone());
        tab.current_dir = PathBuf::from("/");
        tab.history = vec![PathBuf::from("/")];
        tab.hist_pos = 0;
        tab.entries.clear();
        let p = self.pane_mut(pane);
        p.tabs.push(tab);
        p.active = p.tabs.len() - 1;
        let scroll = p.active_tab().scroll_handle.clone();
        self.active_pane = pane;
        self.remote_error = None;
        cx.notify();

        let use_system = prefs().ssh_use_system;
        cx.spawn(async move |this, cx| {
            let s = server.clone();
            let home = cx
                .background_spawn(async move { sftp_home(&s, use_system) })
                .await;
            let _ = this.update(cx, |this, cx| {
                // A drop can move this placeholder, or the user may close it
                // and open another tab at the same index before SSH responds.
                let Some((pane, tab_ix)) = this.panes.iter().enumerate().find_map(|(i, p)| {
                    p.tabs.iter().position(|t| std::rc::Rc::ptr_eq(&t.scroll_handle.0, &scroll.0))
                        .map(|tab| (i, tab))
                }) else { return };
                match home {
                    Ok(home) => {
                        let dir = PathBuf::from(&home);
                        {
                            let tab = &mut this.panes[pane].tabs[tab_ix];
                            tab.current_dir = dir.clone();
                            tab.deepest = Some(dir.clone());
                            tab.history = vec![dir];
                            tab.hist_pos = 0;
                        }
                        if this.panes[pane].active == tab_ix {
                            this.reload_pane(pane, cx);
                        }
                    }
                    Err(e) => {
                        // Drop the failed placeholder tab and reopen the editor
                        // pre-filled so the user can fix the settings and retry.
                        this.close_tab(pane, tab_ix, cx);
                        this.remote_error = Some(format!("{}: {e}", server.name));
                        this.edit_server(&server, cx);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Show Settings as a tab: switch to it if one is open in any pane,
    /// else add one to the active pane.
    pub(crate) fn open_settings_tab(&mut self, cx: &mut Context<Self>) {
        for (pi, p) in self.panes.iter().enumerate() {
            if let Some(ti) = p.tabs.iter().position(|t| t.settings) {
                self.select_tab(pi, ti, cx);
                return;
            }
        }
        if self.settings_view.is_none() {
            self.settings_view = Some(cx.new(Settings::new));
        }
        let pane = self.active_pane;
        let mut tab = Tab::new(home_dir());
        tab.settings = true;
        let p = self.pane_mut(pane);
        p.tabs.push(tab);
        p.active = p.tabs.len() - 1;
        cx.notify();
    }

    /// Select a tab in a pane.
    pub(super) fn select_tab(&mut self, pane: usize, tab: usize, cx: &mut Context<Self>) {
        let Some(p) = self.panes.get_mut(pane) else { return };
        if tab >= p.tabs.len() { return; }
        p.active = tab;
        self.active_pane = pane;
        cx.notify();
        self.prewarm_icons(cx);
        // Re-list it: a hidden tab isn't watched, so its folder may have
        // changed (or it never finished loading). Its rows stay up meanwhile.
        if self.tab(pane).remote.is_none() || self.tab(pane).listed.is_none() {
            self.reload_pane(pane, cx);
        }
    }

    /// Open a copy of `tab` (same folder) right after it in the same pane.
    pub(super) fn duplicate_tab(&mut self, pane: usize, tab: usize, cx: &mut Context<Self>) {
        if pane >= self.panes.len() || tab >= self.panes[pane].tabs.len() {
            return;
        }
        let dir = self.panes[pane].tabs[tab].current_dir.clone();
        let remote = self.panes[pane].tabs[tab].remote.clone();
        let mut new = Tab::new(dir);
        new.remote = remote;
        let p = self.pane_mut(pane);
        p.tabs.insert(tab + 1, new);
        p.active = tab + 1;
        self.active_pane = pane;
        self.reload_pane(pane, cx);
    }

    /// Close every tab in `pane` except `keep`.
    pub(super) fn close_other_tabs(&mut self, pane: usize, keep: usize, cx: &mut Context<Self>) {
        if pane >= self.panes.len() || keep >= self.panes[pane].tabs.len() {
            return;
        }
        let kept = self.panes[pane].tabs.remove(keep);
        let p = self.pane_mut(pane);
        p.tabs.clear();
        p.tabs.push(kept);
        p.active = 0;
        self.active_pane = pane;
        cx.notify();
    }

    pub(super) fn close_tab(&mut self, pane: usize, tab: usize, cx: &mut Context<Self>) {
        let previous = self.panes.len();
        let was_active = self.panes.get(pane).is_some_and(|p| p.active == tab);
        let Some(removed) = Pane::close_tab(&mut self.panes, pane, tab) else { return };
        let collapsed = self.panes.len() < previous;
        self.active_pane = self.active_pane.min(self.panes.len() - 1);

        if collapsed || was_active {
            self.rename = None;
            self.context_menu = None;
            self.sort_menu = None;
            self.sidebar_menu = None;
            self.hovered = None;
            self.marquee = None;
            self.drag_candidate = None;
            self.drop_hover = None;
            self.kb_pivot = None;
            self.resize = None;
            self.scroll_drag = None;
            self.hbar_drag = None;
            self.batch_rename = None;
            self.confirm_delete = None;
            self.confirm_drop_move = None;
            self.conflict_dialog = None;
            if self.new_file_dialog.is_some() {
                self.close_new_file_dialog(cx);
            }
        }
        if collapsed {
            self.begin_collapse_anim(pane == 0);
            self.split_ratio = 0.5;
        }
        if !self.has_tabs() {
            self.last_closed_dir = (!removed.settings && removed.remote.is_none()).then_some(removed.current_dir);
            self.collapse_anim = None;
            self.term_focused = false;
            self.preview_req = self.preview_req.wrapping_add(1);
            self.preview_for = None;
            self.preview_last = None;
            self.preview_loading = None;
            crate::preview::media_hide();
        } else if was_active {
            // A hidden tab may have missed the result of its directory load.
            let visible = pane.min(self.panes.len() - 1);
            if !self.tab(visible).settings {
                self.reload_pane(visible, cx);
            }
        }
        self.save_session();
        cx.notify();
    }

    /// Move a dragged tab to a destination pane at `to_index`. `to_pane ==
    /// panes.len()` means "create a new pane on the right" (the drag-to-split).
    pub(super) fn move_tab(&mut self, from: TabDrag, to_pane: usize, to_index: usize, cx: &mut Context<Self>) {
        clear_drag_flags();
        self.drop_hover = None;
        if !self.pane_has_tabs(from.pane) {
            return;
        }
        // Two panes max: a split-zone drop while the canvas is already split
        // moves the tab to the end of the right pane instead of creating an
        // invisible third pane.
        let (to_pane, to_index) = if to_pane >= self.panes.len() && self.panes.len() >= 2 {
            let right = self.panes.len() - 1;
            (right, self.panes[right].tabs.len())
        } else {
            (to_pane, to_index)
        };
        let splitting = to_pane >= self.panes.len();
        // Don't bother splitting when the source pane has a single tab and we'd
        // just move it to a brand-new pane (no visible change).
        if splitting && self.panes[from.pane].tabs.len() == 1 && self.panes.len() == 1 {
            return;
        }
        let Some(tab) = self.panes[from.pane].remove_tab(from.tab) else { return };

        if splitting {
            // New pane on the right with just this tab.
            // The new pane starts with the source pane's column widths.
            let widths = self.panes[from.pane].widths;
            self.panes.push(Pane { tabs: vec![tab], active: 0, widths });
            self.split_ratio = 0.5;
            self.split_epoch += 1;
            self.collapse_anim = None;
            // Drop the source pane if it's now empty.
            if self.panes[from.pane].tabs.is_empty() {
                self.panes.remove(from.pane);
            }
            self.active_pane = self.panes.len() - 1;
        } else {
            // Account for removal shifting indices when within the same pane.
            let mut dst = to_pane;
            let mut idx = to_index;
            if to_pane == from.pane && from.tab < to_index {
                idx = idx.saturating_sub(1);
            }
            // Insert, then prune an emptied source pane (which may shift dst).
            let src_now_empty = self.panes[from.pane].tabs.is_empty();
            let at = idx.min(self.panes[dst].tabs.len());
            self.panes[dst].tabs.insert(at, tab);
            let new_len = self.panes[dst].tabs.len();
            self.panes[dst].active = at.min(new_len - 1);
            if src_now_empty && from.pane != dst {
                self.panes.remove(from.pane);
                if from.pane < dst {
                    dst -= 1;
                }
                self.begin_collapse_anim(from.pane == 0);
                self.split_ratio = 0.5;
            }
            self.active_pane = dst;
        }
        if self.active_pane >= self.panes.len() {
            self.active_pane = self.panes.len() - 1;
        }
        // Load callbacks are keyed by pane. Moving a loading tab (or exposing
        // a previously hidden tab) invalidates its original callback.
        for pane in 0..self.panes.len() {
            let tab = self.tab(pane);
            if !tab.settings && (tab.loading || tab.listed.is_none()) {
                self.reload_pane(pane, cx);
            }
        }
        self.save_session();
        cx.notify();
        self.prewarm_icons(cx);
    }

    // ----- selection -----

    /// The paths shown in `pane`, in display order (respecting the find filter).
    pub(super) fn display_paths(&self, pane: usize) -> Vec<PathBuf> {
        let tab = self.tab(pane);
        let dir = &tab.current_dir;
        if tab.find_query.is_some() {
            tab.find_results
                .iter()
                .map(|&i| tab.entries[i].path(dir))
                .collect()
        } else {
            tab.entries.iter().map(|e| e.path(dir)).collect()
        }
    }

    /// Make `path` the inspector focus and load its preview/info.
    pub(super) fn focus_entry(&mut self, pane: usize, path: PathBuf, cx: &mut Context<Self>) {
        self.tab_mut(pane).anchor = Some(path.clone());
        self.preview_page = 0;
        // Remote files aren't on the local disk, so QuickLook/PDF rendering
        // can't read them directly. Fetch a copy to a temp cache and preview
        // that (images & PDFs only, size-capped). Info (local stat) is skipped.
        if self.tab(pane).remote.is_some() {
            let size = {
                let tab = self.tab(pane);
                let dir = tab.current_dir.clone();
                tab.entries
                    .iter()
                    .find(|e| e.path(&dir) == path)
                    .map(|e| e.size)
                    .unwrap_or(0)
            };
            self.ensure_remote_preview(path, size, cx);
            cx.notify();
            return;
        }
        // Gallery's big image uses the thumbnail cache; the pane its own.
        if self.tab(pane).view == ViewMode::Gallery {
            self.ensure_preview(path.clone(), true, cx);
        }
        self.request_preview(path.clone(), cx);
        if prefs().preview && prefs().preview_pages {
            self.ensure_pdf_page(path.clone(), 0, cx);
        }
        self.ensure_info(path, cx);
    }

    /// Single-click: select just this item.
    pub(super) fn select_entry(&mut self, pane: usize, path: PathBuf, cx: &mut Context<Self>) {
        self.active_pane = pane;
        self.rename = None;
        {
            let tab = self.tab_mut(pane);
            tab.selection.clear();
            tab.selection.insert(path.clone());
        }
        cx.notify();
        self.focus_entry(pane, path, cx);
    }

    /// Cmd-click: toggle this item's membership in the selection.
    pub(super) fn toggle_entry(&mut self, pane: usize, path: PathBuf, cx: &mut Context<Self>) {
        self.active_pane = pane;
        self.rename = None;
        let now_selected = {
            let tab = self.tab_mut(pane);
            if tab.selection.contains(&path) {
                tab.selection.remove(&path);
                false
            } else {
                tab.selection.insert(path.clone());
                true
            }
        };
        cx.notify();
        if now_selected {
            self.focus_entry(pane, path, cx);
        }
    }

    /// Shift-click: select the contiguous range from the anchor to this item.
    pub(super) fn range_select(&mut self, pane: usize, path: PathBuf, cx: &mut Context<Self>) {
        self.active_pane = pane;
        self.rename = None;
        let paths = self.display_paths(pane);
        let to = paths.iter().position(|p| p == &path);
        let from = self
            .tab(pane)
            .anchor
            .as_ref()
            .and_then(|a| paths.iter().position(|p| p == a));
        let sel: HashSet<PathBuf> = match (from, to) {
            (Some(a), Some(b)) => {
                let (lo, hi) = (a.min(b), a.max(b));
                paths[lo..=hi].iter().cloned().collect()
            }
            _ => std::iter::once(path.clone()).collect(),
        };
        self.tab_mut(pane).selection = sel;
        cx.notify();
        // Keep the existing anchor; just refresh the inspector to the clicked one.
        self.focus_entry(pane, path, cx);
    }

    /// The virtual root shares its pane listing, including the user's sort order.
    pub(super) fn pane_column_entries(&self, pane: usize, dir: &Path, cx: &Context<Self>) -> Cow<'_, [Entry]> {
        let tab = self.tab(pane);
        if tab.remote.is_none() && crate::macos::is_finder_recents(dir) {
            Cow::Borrowed(&tab.entries)
        } else {
            Cow::Owned(column_entries(dir, cx))
        }
    }

    /// Shift-click range select within one Column-view column: select every item
    /// between the anchor and `target` in that column's listing. Falls back to a
    /// single selection when the anchor isn't in this column.
    fn range_select_column(
        &mut self,
        pane: usize,
        col_index: usize,
        target: PathBuf,
        cx: &mut Context<Self>,
    ) {
        // The directory this column lists: column 0 is the current dir, deeper
        // columns come from the drill-in chain.
        let dir = if col_index == 0 {
            self.tab(pane).current_dir.clone()
        } else {
            match self.tab(pane).col_chain.get(col_index - 1) {
                Some(d) => d.clone(),
                None => return,
            }
        };
        let paths: Vec<PathBuf> = self.pane_column_entries(pane, &dir, cx)
            .iter()
            .map(|e| e.path(&dir))
            .collect();
        let to = paths.iter().position(|p| p == &target);
        let from = self
            .tab(pane)
            .anchor
            .as_ref()
            .and_then(|a| paths.iter().position(|p| p == a));
        let sel: HashSet<PathBuf> = match (from, to) {
            (Some(a), Some(b)) => {
                let (lo, hi) = (a.min(b), a.max(b));
                paths[lo..=hi].iter().cloned().collect()
            }
            _ => std::iter::once(target.clone()).collect(),
        };
        // Don't extend the drill-in past this column while range-selecting.
        self.tab_mut(pane).col_chain.truncate(col_index);
        self.tab_mut(pane).selection = sel;
        cx.notify();
    }

    /// Whether a marquee drag is in flight with real displacement — used to
    /// swallow the row click that lands on the same mouse-up (row `on_click`
    /// bubbles before the root's `end_marquee`), so finishing a box-select over
    /// a row doesn't replace the fresh multi-selection with that one row.
    /// Stationary press-releases (displacement ≈ 0) still click through.
    pub(super) fn marquee_click_suppressed(&self) -> bool {
        self.marquee.is_some_and(|(pane, s, c)| {
            // The anchor is content-space; convert the cursor before comparing
            // (comparing across spaces would suppress every click once the
            // list is scrolled). Scroll during the marquee counts as movement —
            // exactly then must the click not collapse the selection.
            let (top, scrolled) = self.list_geometry(pane);
            let cur_c = c.1 - top + scrolled;
            (c.0 - s.0).abs().max((cur_c - s.1).abs()) > 6.0
        })
    }

    /// Dispatch a left-click on an item, honoring Cmd / Shift modifiers.
    pub(crate) fn click_entry(
        &mut self,
        pane: usize,
        path: PathBuf,
        is_dir: bool,
        ev: &ClickEvent,
        cx: &mut Context<Self>,
    ) {
        if self.marquee_click_suppressed() {
            return;
        }
        self.inspector_closed = false;
        self.active_pane = pane;
        self.term_focused = false;
        let mods = ev.modifiers();
        if mods.platform {
            self.toggle_entry(pane, path, cx);
        } else if mods.shift {
            self.range_select(pane, path, cx);
        } else if is_dir {
            // With "double-click to open folders", the first click only selects.
            if prefs().double_click_folders && ev.click_count() < 2 {
                self.select_entry(pane, path, cx);
            } else {
                self.navigate_in(pane, path, cx);
            }
        } else if ev.click_count() >= 2 {
            self.open_path(pane, path, false, cx);
        } else {
            self.select_entry(pane, path, cx);
        }
    }

    /// A pane list's `(viewport_top, scrolled)` in window coords / content px —
    /// the numbers needed to convert between window y and content y.
    fn list_geometry(&self, pane: usize) -> (f32, f32) {
        let st = self.tab(pane).scroll_handle.0.borrow();
        let top = f64::from(st.base_handle.bounds().origin.y) as f32;
        let scrolled = (-(f64::from(st.base_handle.offset().y) as f32)).max(0.0);
        (top, scrolled)
    }

    /// Start a marquee (rubber-band) selection from empty list space.
    ///
    /// The anchor is stored in CONTENT coordinates (`y - list_top + scrolled`),
    /// not window coordinates: the list can scroll underneath an in-flight
    /// marquee (wheel/trackpad, or edge auto-scroll), and a window-space anchor
    /// would slide with the scroll — moving the box off the rows it had already
    /// swept and re-selecting the wrong ones.
    pub(super) fn begin_marquee(&mut self, pane: usize, x: f32, y: f32, cx: &mut Context<Self>) {
        if mq_log() {
            eprintln!("[mq] begin pane={pane} at ({x:.0},{y:.0})");
        }
        self.active_pane = pane;
        self.term_focused = false;
        self.rename = None;
        {
            let tab = self.tab_mut(pane);
            tab.selection.clear();
            tab.anchor = None;
        }
        let (top, scrolled) = self.list_geometry(pane);
        self.marquee = Some((pane, (x, y - top + scrolled), (x, y)));
        // Auto-scroll while the drag sits past the top/bottom edge of the list,
        // so a marquee can keep selecting through folders taller than the view.
        // A timer loop (not mouse-move driven) so it scrolls even while the
        // cursor holds still past the edge; it exits when the marquee ends.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
                let alive = this
                    .update(cx, |this, cx| {
                        if this.marquee.is_none() {
                            return false;
                        }
                        this.marquee_autoscroll_tick(cx);
                        true
                    })
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    /// One 16ms step for an active marquee. Recomputes the selection against
    /// the CURRENT scroll position (the wheel/trackpad can scroll the list
    /// mid-marquee with no mouse-move event — the content-space anchor stays
    /// glued, and the rows under the box change), then, if the pointer sits in
    /// an edge zone, auto-scrolls — slow near the edge, faster further past it.
    fn marquee_autoscroll_tick(&mut self, cx: &mut Context<Self>) {
        let Some((pane, _, cur)) = self.marquee else {
            return;
        };
        if !self.pane_has_tabs(pane) {
            return;
        }
        // Track external scrolls: re-derive selection + box from the live
        // scroll offset every tick (cheap — only the covered rows).
        self.update_marquee(cur.0, cur.1, cx);
        let Some((pane, start, cur)) = self.marquee else {
            return;
        };
        // Distance past the viewport edge decides direction and speed.
        let (top, bottom, scrolled, max) = {
            let st = self.tab(pane).scroll_handle.0.borrow();
            let b = st.base_handle.bounds();
            let top = f64::from(b.origin.y) as f32;
            let bottom = top + f64::from(b.size.height) as f32;
            let scrolled = (-(f64::from(st.base_handle.offset().y) as f32)).max(0.0);
            let max = f64::from(st.base_handle.max_offset().height) as f32;
            (top, bottom, scrolled, max)
        };
        if max <= 1.0 {
            return; // everything fits; nothing to scroll
        }
        // Scroll when the cursor is within an edge ZONE inside the viewport, not
        // only past the edge — when the list reaches the window bottom the
        // cursor may never report coordinates beyond it. Zone-scrolling only
        // engages once the box has actually been dragged a little, so a plain
        // press inside a zone doesn't scroll; after that the zone side alone
        // picks the direction (an anchor-side gate here would block reversing:
        // after a long down-scroll the glued anchor clamps to the top edge and
        // no reachable in-zone position passes it).
        const ZONE: f32 = 28.0;
        // `start` is content-space; convert the cursor for the displacement gate.
        let cur_content_y = cur.1 - top + scrolled;
        let moved =
            (cur.0 - start.0).abs().max((cur_content_y - start.1).abs()) > 8.0;
        let overshoot = if moved && cur.1 < top + ZONE {
            (cur.1 - (top + ZONE)).min(-0.1) // negative → scroll up
        } else if moved && cur.1 > bottom - ZONE {
            (cur.1 - (bottom - ZONE)).max(0.1) // positive → scroll down
        } else {
            if mq_log() {
                eprintln!(
                    "[mq] tick idle: cur.y={:.0} top={top:.0} bottom={bottom:.0} moved={moved} zone={ZONE}",
                    cur.1
                );
            }
            return; // outside both zones, or the box hasn't been dragged yet
        };
        if mq_log() {
            eprintln!(
                "[mq] tick scroll: cur.y={:.0} overshoot={overshoot:.0} scrolled={scrolled:.0}/{max:.0}",
                cur.1
            );
        }
        // ~2px/tick at the zone boundary up to ~28px/tick (≈1700px/s) far past
        // the edge — "slowly or faster depending on where the mouse is".
        let speed = (overshoot.abs() * 0.22).clamp(2.0, 28.0);
        let target = (scrolled + speed.copysign(overshoot)).clamp(0.0, max);
        let applied = target - scrolled;
        if applied.abs() < 0.5 {
            return; // already at that end of the list
        }
        {
            let st = self.tab(pane).scroll_handle.0.borrow();
            let x = st.base_handle.offset().x;
            st.base_handle.set_offset(point(x, px(-target)));
        }
        let _ = applied; // the content-space anchor is scroll-invariant
        self.mark_scrolled(pane, cx); // show the scrollbar while auto-scrolling
        // Recompute the covered rows against the new scroll position.
        self.update_marquee(cur.0, cur.1, cx);
    }

    /// Update the marquee end point and recompute which rows it covers.
    pub(super) fn update_marquee(&mut self, x: f32, y: f32, cx: &mut Context<Self>) {
        let Some((pane, start, _)) = self.marquee else {
            return;
        };
        if !self.pane_has_tabs(pane) { return; }
        if mq_log() {
            eprintln!("[mq] move ({x:.0},{y:.0})");
        }
        self.marquee = Some((pane, start, (x, y)));

        // Map the vertical span to row indices using the list's geometry.
        let (list_top, scrolled) = self.list_geometry(pane);
        // The anchor (`start.1`) is content-space; only the cursor converts.
        let cur_c = y - list_top + scrolled;
        let c0 = start.1.min(cur_c).max(0.0);
        let c1 = start.1.max(cur_c).max(0.0);
        let i0 = (c0 / ROW_H).floor() as i64;
        let i1 = (c1 / ROW_H).floor() as i64;
        // Row 0 is the ".." entry when present; offset to display indices.
        let has_parent =
            self.tab(pane).find_query.is_none() && prefs().show_parent && self.tab(pane).parent_dir().is_some();
        let off = i64::from(has_parent);
        let grouped = self.tab(pane).grouped();
        // Only touch the covered rows — cloning every path in the directory per
        // mouse-move made marquee drags crawl in large folders.
        let mut sel = HashSet::new();
        {
            let tab = self.tab(pane);
            let find = tab.find_query.is_some();
            let len = if find {
                tab.find_results.len()
            } else {
                tab.rows_len()
            };
            for i in i0..=i1 {
                let di = i - off;
                if di < 0 {
                    continue;
                }
                let di = di as usize;
                if di >= len {
                    break;
                }
                let ix = if find {
                    tab.find_results[di]
                } else if grouped {
                    match tab.row_ref(di) {
                        Some(RowRef::Entry(e)) => e,
                        _ => continue, // section header: not selectable
                    }
                } else {
                    di
                };
                sel.insert(tab.entries[ix].path(&tab.current_dir));
            }
        }
        self.tab_mut(pane).selection = sel;
        cx.notify();
    }

    pub(super) fn end_marquee(&mut self, cx: &mut Context<Self>) {
        if let Some((pane, _, _)) = self.marquee.take() {
            // Give the marquee'd selection a focused item so Enter (rename),
            // the inspector, and shift-extension have a target.
            if self.tab(pane).anchor.is_none() {
                let last = self
                    .display_paths(pane)
                    .into_iter()
                    .rev()
                    .find(|p| self.tab(pane).selection.contains(p));
                if let Some(p) = last {
                    self.focus_entry(pane, p, cx);
                }
            }
            cx.notify();
        }
    }

    /// Recompute [`Self::drop_hover`] from the drag position. Runs on every
    /// (synthesized) mouse move while a drag is in flight; notifies only when
    /// the target actually changes.
    pub(super) fn update_drop_hover(&mut self, x: f32, y: f32, cx: &mut Context<Self>) {
        if !cx.has_active_drag() {
            clear_drag_flags();
        }
        let next = if cx.has_active_drag() && !TAB_DRAG_LIVE.load(Ordering::Relaxed) && !FOLDER_DRAG_LIVE.load(Ordering::Relaxed) {
            self.compute_drop_hover(x, y)
        } else {
            None
        };
        if self.drop_hover != next {
            self.drop_hover = next;
            cx.notify();
        }
    }

    /// Which drop target is under (x, y): a folder row's name cell → that
    /// folder, anywhere else in a pane → the pane's directory. Mirrors the
    /// actual drop hitboxes (name cell = 12px row padding + name column).
    fn compute_drop_hover(&self, x: f32, y: f32) -> Option<(usize, Option<usize>)> {
        for pane in 0..self.panes.len() {
            let tab = self.tab_opt(pane)?;
            let (origin, size, scrolled) = {
                let st = tab.scroll_handle.0.borrow();
                let b = st.base_handle.bounds();
                let scr = (-(f64::from(st.base_handle.offset().y) as f32)).max(0.0);
                (b.origin, b.size, scr)
            };
            let (y0, h) = (f64::from(origin.y) as f32, f64::from(size.height) as f32);
            // The pane's horizontal extent must come from the VIEWPORT (the
            // hscroll wrapper) — the list's own bounds grow to the full column
            // width, which can silently extend underneath the neighbor pane
            // when the columns are wider than a split pane.
            let vp = tab.h_scroll.bounds();
            let (mut x0, mut w) = (
                f64::from(vp.origin.x) as f32,
                f64::from(vp.size.width) as f32,
            );
            if w <= 1.0 {
                // Views that don't track the hscroll wrapper (Icons, …) use
                // the list bounds, which don't overflow there.
                x0 = f64::from(origin.x) as f32;
                w = f64::from(size.width) as f32;
            }
            if w <= 1.0 || x < x0 || x >= x0 + w {
                continue;
            }
            if self.panes.len() == 1 && DIR_DRAG_LIVE.load(Ordering::Relaxed)
                && x >= x0 + w * 0.76 && y >= TITLEBAR_H + TAB_H
            {
                return None;
            }
            // Fine-grained folder targeting only in the List view.
            if tab.view != ViewMode::List || y < y0 || y >= y0 + h {
                return Some((pane, None));
            }
            let row = ((y - y0 + scrolled) / ROW_H).floor();
            if row < 0.0 {
                return Some((pane, None));
            }
            let row = row as usize;
            let find_active = tab.find_query.is_some();
            let has_parent =
                !find_active && prefs().show_parent && tab.parent_dir().is_some();
            let count = if find_active {
                tab.find_results.len()
            } else {
                tab.rows_len() + usize::from(has_parent)
            };
            if row >= count {
                return Some((pane, None));
            }
            // Inside the name cell horizontally? (Row padding is px_3 = 12,
            // shifted by any horizontal column scroll.)
            let hx = f64::from(tab.h_scroll.offset().x) as f32;
            let name_x0 = x0 + hx + 12.0;
            if x < name_x0 || x >= name_x0 + self.fitted_widths(pane).name {
                return Some((pane, None));
            }
            // ".." row targets the parent; entries target real folders only.
            let is_folder = if has_parent && row == 0 {
                true
            } else {
                if find_active {
                    tab.entries.get(tab.find_results[row]).is_some_and(|e| e.is_dir)
                } else {
                    match tab.row_ref(row - usize::from(has_parent)) {
                        Some(RowRef::Entry(ix)) => tab.entries.get(ix).is_some_and(|e| e.is_dir),
                        _ => false,
                    }
                }
            };
            return Some((pane, is_folder.then_some(row)));
        }
        None
    }

    /// If a left-press on a row has moved past the drag threshold, hand the
    /// current selection to a native macOS drag session so the files can be
    /// dropped into Finder, Claude, Mail, or any other app (and back into
    /// Folio's own folders/panes, which arrive as an external-file drop).
    pub(super) fn maybe_start_os_drag(&mut self, x: f32, y: f32, window: &Window, cx: &mut Context<Self>) {
        let Some((pane, path, (sx, sy))) = self.drag_candidate.clone() else {
            return;
        };
        if (x - sx).abs() < 6.0 && (y - sy).abs() < 6.0 {
            return; // still within the click slop; not a drag yet
        }
        self.drag_candidate = None;
        self.marquee = None;

        // Drag the whole selection if the pressed item is part of it; otherwise
        // just the pressed item.
        let Some(tab) = self.tab_opt(pane) else { return };
        let sel = &tab.selection;
        let mut paths: Vec<PathBuf> = if sel.contains(&path) {
            sel.iter().cloned().collect()
        } else {
            vec![path.clone()]
        };
        paths.sort();

        if let Some(view) = ns_view_ptr(window) {
            DIR_DRAG_LIVE.store(paths.iter().any(|p| p.is_dir()), Ordering::Relaxed);
            start_os_file_drag(view, &paths);
        }
        cx.notify();
    }

    /// The visible marquee rectangle for `pane` (in the listing-local frame).
    pub(super) fn marquee_rect(&self, pane: usize) -> Option<AnyElement> {
        let (mp, start, cur) = self.marquee?;
        if mp != pane {
            return None;
        }
        let (ox, oy) = {
            let st = self.tab(pane).scroll_handle.0.borrow();
            let o = st.base_handle.bounds().origin;
            (f64::from(o.x) as f32, f64::from(o.y) as f32)
        };
        // The anchor is content-space: convert to window y with the LIVE scroll
        // offset, so the box's fixed edge glides with the content when the list
        // scrolls under an in-flight marquee.
        let (_, scrolled) = self.list_geometry(pane);
        let start_y = start.1 + oy - scrolled;
        let x = start.0.min(cur.0) - ox;
        let y = start_y.min(cur.1) - oy;
        let w = (start.0 - cur.0).abs();
        let mut h = (start_y - cur.1).abs();
        // Clamp to the container: when the anchored edge has scrolled off the
        // top, shrink the height by the clipped amount (clamping only `top`
        // would push the box's far edge past the cursor).
        if y < 0.0 {
            h = (h + y).max(0.0);
        }
        let t = theme();
        Some(
            div()
                .absolute()
                .left(px(x.max(0.0)))
                .top(px(y.max(0.0)))
                .w(px(w))
                .h(px(h))
                .bg(Theme::alpha(t.accent, 0x22))
                .border_1()
                .border_color(rgb(t.accent))
                .into_any_element(),
        )
    }

    // ----- column (Miller) view -----

    /// Handle a click in column `col_index` of the Column view.
    pub(crate) fn column_click(
        &mut self,
        pane: usize,
        col_index: usize,
        target: PathBuf,
        is_dir: bool,
        ev: &ClickEvent,
        cx: &mut Context<Self>,
    ) {
        self.inspector_closed = false;
        self.active_pane = pane;
        self.term_focused = false;
        let mods = ev.modifiers();
        // Cmd-click: toggle this item in a multi-selection without navigating or
        // collapsing the columns to its right (Finder-style non-contiguous pick).
        if mods.platform {
            let tab = self.tab_mut(pane);
            if !tab.selection.remove(&target) {
                tab.selection.insert(target.clone());
            }
            tab.anchor = tab.selection.iter().next().cloned();
            cx.notify();
            return;
        }
        // Shift-click: select the inclusive range from the anchor to here within
        // this column (everything in between), like Finder.
        if mods.shift {
            self.range_select_column(pane, col_index, target, cx);
            return;
        }
        if is_dir {
            if ev.click_count() >= 2 {
                // Double-click drills in as the new root.
                self.navigate_in(pane, target, cx);
                return;
            }
            let tab = self.tab_mut(pane);
            tab.col_chain.truncate(col_index);
            tab.col_chain.push(target.clone());
            tab.selection.clear();
            tab.selection.insert(target.clone());
            // Anchor this item so a following Shift-click can range from it.
            tab.anchor = Some(target);
            cx.notify();
        } else {
            {
                let tab = self.tab_mut(pane);
                tab.col_chain.truncate(col_index);
                tab.selection.clear();
                tab.selection.insert(target.clone());
            }
            if ev.click_count() >= 2 {
                self.open_path(pane, target, false, cx);
            } else {
                cx.notify();
                self.focus_entry(pane, target, cx);
            }
        }
    }

    // ----- keyboard arrow navigation -----

    /// Columns across the grid in Icons view (from the last measured width).
    pub(super) fn icon_cols(&self, pane: usize) -> usize {
        let width = self.pane_list_width(pane).max(240.0);
        ((width / 108.0).floor() as usize).max(1)
    }

    /// Move the selection with an arrow key. `dx`/`dy` are -1/0/1.
    pub(super) fn arrow_move(&mut self, pane: usize, dx: i32, dy: i32, cx: &mut Context<Self>) {
        self.active_pane = pane;
        match self.tab(pane).view {
            ViewMode::Columns => self.arrow_columns(pane, dx, dy, cx),
            ViewMode::Icons => {
                let cols = self.icon_cols(pane) as i32;
                self.arrow_grid(pane, dx + dy * cols, cx);
            }
            // List & Gallery are 1-D: only up/down move.
            _ => {
                if dy != 0 {
                    self.arrow_grid(pane, dy, cx);
                }
            }
        }
    }

    /// Move the anchor by `delta` positions in display order (List/Icons/Gallery).
    pub(super) fn arrow_grid(&mut self, pane: usize, delta: i32, cx: &mut Context<Self>) {
        let paths = self.display_paths(pane);
        if paths.is_empty() {
            return;
        }
        let cur = self
            .tab(pane)
            .anchor
            .as_ref()
            .and_then(|a| paths.iter().position(|p| p == a));
        let ni = match cur {
            Some(i) => (i as i32 + delta).clamp(0, paths.len() as i32 - 1),
            None => 0,
        };
        let target = paths[ni as usize].clone();
        {
            let tab = self.tab_mut(pane);
            tab.selection.clear();
            tab.selection.insert(target.clone());
        }
        // Keep the row/cell visible (List uses a ".." offset; Icons rows of N).
        let view = self.tab(pane).view;
        let offset = usize::from(
            self.tab(pane).find_query.is_none()
                && prefs().show_parent
                && self.tab(pane).parent_dir().is_some(),
        );
        let item = match view {
            ViewMode::Icons => ni as usize / self.icon_cols(pane),
            _ => self.tab(pane).entry_row(ni as usize) + offset,
        };
        self.tab(pane).scroll_handle.scroll_to_item(item, ScrollStrategy::Center);
        // Keyboard scrolling shows the overlay scrollbar too.
        self.mark_scrolled(pane, cx);
        // Repaint now. Don't lean on the scrollbar fade ticker: its timer
        // shares GPUI's background thread pool, so if that pool is saturated
        // (e.g. by hung QuickLook calls) the ticker never fires and the new
        // selection doesn't show until something else (a mouse move) repaints.
        cx.notify();
        self.focus_entry(pane, target, cx);
    }

    /// Arrow navigation within the Column (Miller) view.
    fn arrow_columns(&mut self, pane: usize, dx: i32, dy: i32, cx: &mut Context<Self>) {
        let base = self.tab(pane).current_dir.clone();
        let mut dirs: Vec<PathBuf> = vec![base];
        dirs.extend(self.tab(pane).col_chain.iter().cloned());
        let mut k = self.tab(pane).col_active.min(dirs.len() - 1);

        if dx < 0 {
            // Move focus to the parent column.
            if k > 0 {
                self.tab_mut(pane).col_active = k - 1;
                cx.notify();
            }
            return;
        }
        if dx > 0 {
            // Move into the selected folder's column, if any.
            if k + 1 < dirs.len() {
                self.tab_mut(pane).col_active = k + 1;
                k += 1;
                // Select the first entry of the new column.
                self.column_set(pane, k, &dirs, 0, cx);
            }
            return;
        }

        // Up / down within column k.
        let dir = dirs[k].clone();
        let entries = self.pane_column_entries(pane, &dir, cx);
        if entries.is_empty() {
            return;
        }
        let sel_k = if k < self.tab(pane).col_chain.len() {
            Some(self.tab(pane).col_chain[k].clone())
        } else {
            self.tab(pane).anchor.clone()
        };
        let cur = sel_k.and_then(|p| entries.iter().position(|e| e.path(&dir) == p));
        let ni = match cur {
            Some(i) => (i as i32 + dy).clamp(0, entries.len() as i32 - 1) as usize,
            None => 0,
        };
        self.column_set(pane, k, &dirs, ni, cx);
    }

    /// Select entry `idx` in column `k` of the Column view (keyboard-driven).
    fn column_set(&mut self, pane: usize, k: usize, dirs: &[PathBuf], idx: usize, cx: &mut Context<Self>) {
        let dir = dirs[k].clone();
        let entries = self.pane_column_entries(pane, &dir, cx);
        let Some(e) = entries.get(idx) else { return };
        let target = e.path(&dir);
        let is_dir = e.is_dir;
        {
            let tab = self.tab_mut(pane);
            tab.col_chain.truncate(k);
            if is_dir {
                tab.col_chain.push(target.clone());
            }
            tab.col_active = k;
            tab.selection.clear();
            tab.selection.insert(target.clone());
        }
        cx.notify();
        self.focus_entry(pane, target, cx);
    }

    /// Width of a pane's list viewport (≈ pane width), from its scroll state.
    pub(super) fn pane_list_width(&self, pane: usize) -> f32 {
        let st = self.tab(pane).scroll_handle.0.borrow();
        f64::from(st.base_handle.bounds().size.width) as f32
    }

    /// Update the split ratio while dragging the divider. `x` is window-relative.
    /// Delta-based: new ratio = ratio-at-grab + (cursor moved) / content width.
    pub(super) fn update_divider(&mut self, x: f32, cx: &mut Context<Self>) {
        let Some((start_x, start_ratio)) = self.divider_drag else {
            return;
        };
        if self.panes.len() < 2 {
            return;
        }
        let content_w = (self.pane_list_width(0) + self.pane_list_width(1)).max(1.0);
        let delta = (x - start_x) / content_w;
        self.split_ratio = (start_ratio + delta).clamp(0.2, 0.8);
        cx.notify();
    }
}
