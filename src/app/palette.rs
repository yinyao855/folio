use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, ClickEvent, ClipboardItem, Context, div, KeyDownEvent, point, prelude::*, px,
    relative, rgb, rgba, ScrollWheelEvent, Window,
};

use crate::i18n;
use crate::config::{home_dir, write_string_list};
use crate::keymap::{
    canon_keystroke, char_byte, KeyAction, keymap, next_word_boundary, prev_word_boundary,
    utf16_at,
};
use crate::macos::{cloud_kind, cloudctl_path, icon_element, ns_view_ptr, show_share_picker};
use crate::model::{
    Action, ClipboardMode, Entry, PALETTE_MAX_ROWS, PALETTE_ROW_H, PaletteAction, PaletteItem, path_label,
    SortKey, Tab, TextField, ViewMode,
};
use crate::prefs::{apply_prefs, palette_alpha, prefs};
use crate::search::{
    command_matches, FileIndex, FilterQuery, find_score, highlighted_text, INDEX_DIRTY_AGE,
    INDEX_MAX_AGE, list_dir_names, match_score, mdfind_content, palette_operator_search,
    search_filesystem, split_path_query,
};
use crate::settings::open_settings_window;
use crate::theme::{Theme, theme};
use crate::ui_widgets::{palette_hint, static_scrollbar_thumb};
use super::Folio;


impl Folio {

    /// (Re)build the ~/ fuzzy index on a background thread, then swap it in.
    /// The previous index keeps serving searches until the new one lands.
    pub(crate) fn build_index(&mut self, cx: &mut Context<Self>) {
        if self.index_building || !crate::macos::has_full_disk_access() {
            return;
        }
        self.index_started = true;
        self.index_building = true;
        self.index_dirty = false;
        cx.spawn(async move |this, cx| {
            let started = Instant::now();
            let index = cx
                .background_spawn(async move { FileIndex::build(home_dir()) })
                .await;
            this.update(cx, |this, cx| {
                this.index = Some(Arc::new(index));
                this.index_building = false;
                this.index_built = Some(Instant::now());
                this.index_build_time = started.elapsed();
                // Re-run a live query against the fresh index — unless the
                // user is already arrowing through the current results.
                if this.palette_open
                    && !this.query.trim().is_empty()
                    && this.selected == 0
                    && this.palette_actions.is_none()
                {
                    this.refresh_palette(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Rebuild the index in the background if it has gone stale: older than
    /// `INDEX_MAX_AGE`, or `INDEX_DIRTY_AGE` after an in-app file operation —
    /// both stretched for slow walks (big cloud drives) so the rebuild never
    /// runs more than a small fraction of the time. Called when the palette
    /// opens, so nothing re-walks the disk while nobody is searching.
    fn refresh_index_if_stale(&mut self, cx: &mut Context<Self>) {
        let Some(built) = self.index_built else {
            return; // the first build is still running
        };
        let max_age = if self.index_dirty {
            INDEX_DIRTY_AGE.max(self.index_build_time * 2)
        } else {
            INDEX_MAX_AGE.max(self.index_build_time * 10)
        };
        if built.elapsed() >= max_age {
            self.build_index(cx);
        }
    }

    // ----- command palette (Cmd+P) -----

    pub(super) fn toggle_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = !self.palette_open;
        if self.palette_open {
            self.query.clear();
            self.query_cursor = 0;
            self.query_anchor = None;
            self.palette_hist_pos = None;
            self.selected = 0;
            self.refresh_palette(cx);
            self.refresh_index_if_stale(cx);
            window.focus(&self.focus);
        }
        cx.notify();
    }

    fn close_palette(&mut self, cx: &mut Context<Self>) {
        self.palette_open = false;
        self.palette_actions = None;
        cx.notify();
    }

    /// Open the command palette pre-targeted at `path`: a single selected item
    /// for that folder with the ⌘K actions dropdown already open (Copy path,
    /// Reveal in Finder, Open in new tab, …). Reached by clicking the
    /// breadcrumb's current-location crumb, which previously just re-navigated
    /// to where you already were. Typing still searches as usual.
    pub(crate) fn open_palette_for_path(
        &mut self,
        pane: usize,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_pane = pane;
        self.palette_open = true;
        self.query.clear();
        self.query_cursor = 0;
        self.query_anchor = None;
        self.palette_hist_pos = None;
        self.selected = 0;
        self.search_gen = self.search_gen.wrapping_add(1); // drop in-flight results
        self.palette_scroll.set_offset(point(px(0.0), px(0.0)));
        self.palette_items = vec![PaletteItem {
            title: path_label(&path),
            subtitle: path.to_string_lossy().into_owned(),
            action: Action::Open(path, true),
            is_dir: true,
            title_hl: Vec::new(),
            subtitle_hl: Vec::new(),
        }];
        self.palette_actions = Some(0); // land straight on the actions list
        window.focus(&self.focus);
        cx.notify();
    }

    /// Default items shown when the query is empty: the available commands.
    fn default_commands(&self) -> Vec<PaletteItem> {
        let Some(tab) = self.active_tab_opt() else { return Vec::new() };
        vec![PaletteItem {
            title: i18n::s().copy_current_directory.to_string(),
            subtitle: tab.current_dir.to_string_lossy().into_owned(),
            action: Action::CopyDir,
            is_dir: true,
            title_hl: Vec::new(),
            subtitle_hl: Vec::new(),
        }]
    }

    /// Recompute the palette contents for the current query. Path-like queries
    /// resolve synchronously; name queries kick off a debounced async search.
    pub(super) fn refresh_palette(&mut self, cx: &mut Context<Self>) {
        self.search_gen = self.search_gen.wrapping_add(1);
        let gen = self.search_gen;
        self.selected = 0;
        self.palette_actions = None;
        self.palette_scroll.set_offset(point(px(0.0), px(0.0)));
        let q = self.query.trim().to_string();

        if q.is_empty() {
            self.palette_items = self.default_commands();
            cx.notify();
            return;
        }

        // Path mode: browse a directory live. Split the query into a base dir
        // and a partial name; list the base's entries, ranked (typo-tolerant)
        // by how well they match the partial.
        if q.starts_with('/') || q.starts_with('~') {
            let (base, partial) = split_path_query(&q);
            if !base.is_dir() {
                self.palette_items = vec![PaletteItem {
                    title: i18n::s().path_not_found.to_string(),
                    subtitle: base.to_string_lossy().into_owned(),
                    action: Action::None,
                    is_dir: false,
                    title_hl: Vec::new(),
                    subtitle_hl: Vec::new(),
                }];
                cx.notify();
                return;
            }

            let mut entries: Vec<_> = list_dir_names(&base).into_iter()
                .map(|(name, is_dir)| Entry::unloaded(name, is_dir)).collect();
            crate::fs_listing::append_icloud_app_containers(&base, &mut entries, false);
            let mut scored: Vec<_> = entries.into_iter().map(|entry| {
                let score = if partial.is_empty() { 0 } else { match_score(&partial, &entry.name) };
                (score, entry)
            }).collect();
            scored.sort_by(|(score_a, a), (score_b, b)| {
                score_b.cmp(score_a)
                    .then_with(|| b.is_dir.cmp(&a.is_dir))
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });

            self.palette_items = scored
                .into_iter()
                .take(50)
                .map(|(_, entry)| {
                    let path = entry.path(&base);
                    let subtitle = path.to_string_lossy().into_owned();
                    PaletteItem {
                        title: entry.name,
                        subtitle,
                        action: Action::Open(path, entry.is_dir),
                        is_dir: entry.is_dir,
                        title_hl: Vec::new(),
                        subtitle_hl: Vec::new(),
                    }
                })
                .collect();
            cx.notify();
            return;
        }

        // Operator-driven search: content:/kind:/ext:/size:/date: run a
        // dedicated global search (Spotlight for content, the index otherwise)
        // instead of the plain fuzzy name lookup below.
        let fq = FilterQuery::parse(&q);
        if fq.content.is_some() || fq.has_local_filters() {
            self.palette_items = Vec::new();
            self.selected = 0;
            cx.notify();
            let index = self.index.clone();
            let home = home_dir();
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(40))
                    .await;
                if !this.update(cx, |this, _| this.search_gen == gen).unwrap_or(false) {
                    return;
                }
                let results = cx
                    .background_spawn(async move {
                        palette_operator_search(&fq, index.as_deref(), &home)
                    })
                    .await;
                this.update(cx, |this, cx| {
                    if this.search_gen != gen {
                        return;
                    }
                    this.palette_items = results;
                    this.selected = 0;
                    cx.notify();
                })
                .ok();
            })
            .detach();
            return;
        }

        // Search from the very first character (the in-memory index is fast
        // enough). Empty queries were already handled above.

        // Built-in commands (e.g. Settings) show instantly, ahead of the
        // async file results, so typing "settings" surfaces it immediately.
        self.palette_items = command_matches(&q);
        self.selected = 0;
        cx.notify();
        let index = self.index.clone();
        let frecency = self.visits.frecency(&home_dir());
        cx.spawn(async move |this, cx| {
            // Debounce: bail if a newer keystroke superseded us.
            cx.background_executor()
                .timer(Duration::from_millis(40))
                .await;
            let current = this.update(cx, |this, _| this.search_gen == gen).unwrap_or(false);
            if !current {
                return;
            }
            // In-memory index (fast, true fuzzy) once built; Spotlight until then.
            let qs = q.clone();
            let hits = match index {
                Some(idx) => {
                    cx.background_spawn(async move { idx.search(&qs, 40, &frecency) })
                        .await
                }
                None => cx.background_spawn(async move { search_filesystem(&qs) }).await,
            };
            this.update(cx, |this, cx| {
                if this.search_gen != gen {
                    return;
                }
                let mut items = command_matches(&q);
                items.extend(hits.into_iter().map(|hit| PaletteItem {
                    title: hit.name,
                    subtitle: hit.path.to_string_lossy().into_owned(),
                    action: Action::Open(hit.path, hit.is_dir),
                    is_dir: hit.is_dir,
                    title_hl: hit.title_hl,
                    subtitle_hl: hit.subtitle_hl,
                }));
                this.palette_items = items;
                this.selected = 0;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn move_selection(&mut self, delta: i64, cx: &mut Context<Self>) {
        let n = self.palette_items.len();
        if n == 0 {
            return;
        }
        let next = (self.selected as i64 + delta).clamp(0, n as i64 - 1);
        self.selected = next as usize;
        // Keep the highlighted row in view as you arrow through a long list.
        self.palette_scroll.scroll_to_item(self.selected);
        cx.notify();
    }

    /// Read-only scroll indicator for the palette results list.
    fn palette_scrollbar_thumb(&self) -> Option<AnyElement> {
        static_scrollbar_thumb(&self.palette_scroll)
    }

    fn activate_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.palette_items.get(self.selected) else {
            return;
        };
        let action = item.action.clone();
        self.record_palette_history();
        match action {
            Action::Open(path, is_dir) => {
                self.close_palette(cx);
                if is_dir {
                    self.navigate_to(path, cx);
                } else {
                    // Enter opens the file itself (Spotlight-style); ⌘K offers
                    // "Show in enclosing folder" for the old navigate behavior.
                    let _ = Command::new("open").arg(&path).spawn();
                }
            }
            Action::CopyDir => {
                let Some(tab) = self.active_tab_opt() else { return };
                let text = tab.current_dir.to_string_lossy().into_owned();
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                self.close_palette(cx);
            }
            Action::OpenSettings => {
                self.close_palette(cx);
                if prefs().settings_in_tab {
                    self.open_settings_tab(cx);
                } else {
                    open_settings_window(cx);
                }
            }
            Action::NewFolder | Action::NewFromTemplate(_) | Action::NewCustomFile => {
                self.close_palette(cx);
                let pane = self.active_pane;
                if self.tab_opt(pane).is_none_or(|t| t.settings) {
                    self.set_notice(i18n::s().new_item_requires_folder.into(), cx);
                    return;
                }
                match action {
                    Action::NewFolder => self.new_folder(pane, window, cx),
                    Action::NewFromTemplate(kind) => self.new_file_from_template(pane, kind, window, cx),
                    _ => self.open_new_file_dialog(pane, window, cx),
                }
            }
            Action::None => {}
        }
    }

    /// The ⌘K actions available for the palette's selected item, with labels.
    fn palette_action_list(&self) -> Vec<(PaletteAction, &'static str)> {
        match self.palette_items.get(self.selected).map(|i| &i.action) {
            Some(Action::Open(_, true)) => vec![
                (PaletteAction::Open, i18n::s().open_folder),
                (PaletteAction::OpenNewTab, i18n::s().open_new_tab),
                (PaletteAction::RevealFinder, i18n::s().reveal_in_finder),
                (PaletteAction::CopyPath, i18n::s().copy_path_action),
            ],
            Some(Action::Open(_, false)) => vec![
                (PaletteAction::Open, i18n::s().open_file),
                (PaletteAction::RevealFolio, i18n::s().show_enclosing_folder),
                (PaletteAction::OpenNewTab, i18n::s().open_folder_new_tab),
                (PaletteAction::RevealFinder, i18n::s().reveal_in_finder),
                (PaletteAction::CopyPath, i18n::s().copy_path_action),
            ],
            _ => Vec::new(),
        }
    }

    /// Run one of the ⌘K actions on the palette's selected item.
    fn run_palette_action(&mut self, act: PaletteAction, cx: &mut Context<Self>) {
        let Some(item) = self.palette_items.get(self.selected) else {
            return;
        };
        let Action::Open(path, is_dir) = item.action.clone() else {
            return;
        };
        self.record_palette_history();
        let parent = || path.parent().map(Path::to_path_buf).unwrap_or_else(|| path.clone());
        match act {
            PaletteAction::Open => {
                self.close_palette(cx);
                if is_dir {
                    self.navigate_to(path, cx);
                } else {
                    let _ = Command::new("open").arg(&path).spawn();
                }
            }
            PaletteAction::RevealFolio => {
                self.close_palette(cx);
                self.navigate_to(parent(), cx);
                let pane = self.active_pane;
                self.reveal_in_pane(pane, path, cx);
            }
            PaletteAction::OpenNewTab => {
                self.close_palette(cx);
                let pane = self.active_pane;
                let dir = if is_dir { path.clone() } else { parent() };
                self.open_folder_tab_at(pane, usize::MAX, dir, cx);
                if !is_dir {
                    self.reveal_in_pane(pane, path, cx);
                }
            }
            PaletteAction::RevealFinder => {
                let _ = Command::new("open").arg("-R").arg(&path).spawn();
                self.close_palette(cx);
            }
            PaletteAction::CopyPath => {
                cx.write_to_clipboard(ClipboardItem::new_string(
                    path.to_string_lossy().into_owned(),
                ));
                self.close_palette(cx);
            }
        }
    }

    // ----- text input (macOS composition: dead keys, accents, IMEs) -----

    /// The text field keystrokes currently type into, if any. While one is
    /// active, characters arrive through `EntityInputHandler` (so macOS can
    /// compose ~ + Space → "~", ´ + e → "é", Japanese input, …) instead of
    /// raw key events.
    pub(super) fn text_field(&self) -> Option<TextField> {
        if self.fda_prompt || self.ssh_ask || self.server_dialog.is_some() {
            return None;
        }
        if self.new_file_dialog.is_some() {
            return Some(TextField::NewFile);
        }
        if self.group_dialog.is_some() {
            return Some(TextField::Group);
        }
        if self.confirm_delete.is_some() || self.confirm_drop_move.is_some() || self.conflict_dialog.is_some() {
            return None;
        }
        if self.shortcut_help.is_some() {
            return Some(TextField::Help);
        }
        if self.batch_rename.is_some() {
            return Some(TextField::Batch);
        }
        if self.info_panel.is_some() {
            return None;
        }
        if self.rename.is_some() {
            return Some(TextField::Rename);
        }
        let p = self.active_pane;
        if self.tab_opt(p).is_some_and(|t| t.editing_path.is_some()) {
            return Some(TextField::Path(p));
        }
        if self.tab_opt(p).is_some_and(|t| t.find_query.is_some()) {
            return Some(TextField::Find(p));
        }
        if self.term_focused && prefs().terminal {
            return Some(TextField::Term);
        }
        if self.context_menu.is_some() {
            return None;
        }
        self.palette_open.then_some(TextField::Palette)
    }

    /// A field's text and cursor (char index).
    pub(super) fn field_state(&self, f: TextField) -> (String, usize) {
        let end = |s: &str| (s.to_string(), s.chars().count());
        match f {
            TextField::Group => end(self.group_dialog.as_deref().unwrap_or("")),
            TextField::NewFile => self.new_file_dialog.as_ref().map(|(_, name)| end(name)).unwrap_or_default(),
            TextField::Help => end(self.shortcut_help.as_deref().unwrap_or("")),
            TextField::Batch => self
                .batch_rename
                .as_ref()
                .map(|b| end(if b.field == 0 { &b.a } else { &b.b }))
                .unwrap_or_default(),
            TextField::Term => end(&self.term_input),
            TextField::Rename => self.rename.as_ref().map(|r| (r.text.clone(), r.cursor)).unwrap_or_default(),
            TextField::Path(p) => {
                let t = self.tab(p);
                (t.editing_path.clone().unwrap_or_default(), t.path_cursor)
            }
            TextField::Find(p) => {
                let t = self.tab(p);
                (t.find_query.clone().unwrap_or_default(), t.find_cursor)
            }
            TextField::Palette => (self.query.clone(), self.query_cursor),
        }
    }

    /// Type `s` at the field's cursor (replacing its selection), with the
    /// same side effects as typing it key by key.
    pub(super) fn field_insert(&mut self, f: TextField, s: &str, cx: &mut Context<Self>) {
        let insertable = !s.is_empty() && !s.chars().any(char::is_control);
        if !insertable && f != TextField::NewFile {
            return;
        }
        match f {
            TextField::NewFile => {
                if let Some((_, name)) = &mut self.new_file_dialog {
                    if insertable {
                        name.push_str(s);
                    }
                    // Composition can remove text even when it inserts nothing.
                    self.check_new_file_name(cx);
                }
            }
            TextField::Group => {
                if let Some(g) = self.group_dialog.as_mut() {
                    g.push_str(s);
                }
            }
            TextField::Help => {
                if let Some(q) = self.shortcut_help.as_mut() {
                    q.push_str(s);
                }
            }
            TextField::Batch => {
                if let Some(b) = self.batch_rename.as_mut() {
                    b.field_mut().push_str(s);
                }
            }
            TextField::Term => self.term_input.push_str(s),
            TextField::Rename => self.rename_insert(s),
            TextField::Path(p) => self.path_insert(p, s),
            TextField::Find(p) => {
                self.find_insert(p, s);
                self.recompute_find(p);
                self.update_content_search(p, cx);
            }
            TextField::Palette => {
                self.palette_insert(s);
                self.refresh_palette(cx);
            }
        }
        cx.notify();
    }

    /// Delete the `n` chars just before the field's cursor (the composing
    /// text being replaced).
    pub(super) fn field_delete_before(&mut self, f: TextField, n: usize) {
        if n == 0 {
            return;
        }
        let pop = |s: &mut String| {
            for _ in 0..n {
                s.pop();
            }
        };
        match f {
            TextField::Group => {
                if let Some(g) = self.group_dialog.as_mut() {
                    pop(g);
                }
            }
            TextField::NewFile => {
                if let Some((_, name)) = &mut self.new_file_dialog {
                    pop(name);
                }
            }
            TextField::Help => {
                if let Some(q) = self.shortcut_help.as_mut() {
                    pop(q);
                }
            }
            TextField::Batch => {
                if let Some(b) = self.batch_rename.as_mut() {
                    pop(b.field_mut());
                }
            }
            TextField::Term => pop(&mut self.term_input),
            TextField::Rename => {
                if let Some(r) = self.rename.as_mut() {
                    r.anchor = Some(r.cursor.saturating_sub(n));
                }
                self.rename_delete_sel();
            }
            TextField::Path(p) => {
                let t = self.tab_mut(p);
                t.path_anchor = Some(t.path_cursor.saturating_sub(n));
                self.path_delete_sel(p);
            }
            TextField::Find(p) => {
                let t = self.tab_mut(p);
                t.find_anchor = Some(t.find_cursor.saturating_sub(n));
                self.find_delete_sel(p);
            }
            TextField::Palette => {
                self.query_anchor = Some(self.query_cursor.saturating_sub(n));
                self.query_delete_sel();
            }
        }
    }

    /// Chars to remove before inserting: the composing text if any, else the
    /// part of `range` (UTF-16) that ends at the cursor — how press-and-hold
    /// accents replace the letter they decorate.
    pub(super) fn ime_replaced_chars(&mut self, f: TextField, range: Option<std::ops::Range<usize>>) -> usize {
        if let Some((mf, n)) = self.ime_marked.take() {
            if mf == f {
                return n;
            }
        }
        let Some(r) = range.filter(|r| r.start < r.end) else { return 0 };
        let (text, cursor) = self.field_state(f);
        if r.end != utf16_at(&text, cursor) {
            return 0;
        }
        text.chars().take(cursor).collect::<Vec<_>>().iter().rev().scan(0usize, |acc, c| {
            *acc += c.len_utf16();
            Some(*acc)
        })
        .take_while(|u| *u <= r.end - r.start)
        .count()
    }

    /// What a keyboard action acts on: the selection (sorted), else the
    /// focused item.
    pub(super) fn action_targets(&self, pane: usize) -> Vec<PathBuf> {
        let tab = self.tab(pane);
        let mut v: Vec<PathBuf> = tab.selection.iter().cloned().collect();
        if v.is_empty() {
            v.extend(tab.anchor.clone());
        }
        v.sort();
        v
    }

    /// Run a bound key action against the active pane.
    fn run_key_action(&mut self, action: KeyAction, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.active_pane;
        let anchor = self.tab_opt(pane).and_then(|t| t.anchor.clone());
        match action {
            KeyAction::GoHome => self.navigate_to(home_dir(), cx),
            KeyAction::GoDesktop => self.navigate_to(home_dir().join("Desktop"), cx),
            KeyAction::GoDownloads => self.navigate_to(home_dir().join("Downloads"), cx),
            KeyAction::GoDocuments => self.navigate_to(home_dir().join("Documents"), cx),
            KeyAction::GoApplications => self.navigate_to(PathBuf::from("/Applications"), cx),
            KeyAction::ShortcutHelp => {
                self.shortcut_help = Some(String::new());
                cx.notify();
            }
            KeyAction::CommandPalette => self.toggle_palette(window, cx),
            KeyAction::NewTab => self.new_tab_in(pane, cx),
            _ if !self.has_tabs() => {}
            KeyAction::CloseTab => {
                let a = self.panes[pane].active;
                self.close_tab(pane, a, cx);
            }
            KeyAction::Find => self.open_find(pane, cx),
            KeyAction::SelectAll => {
                let all: HashSet<PathBuf> = self.display_paths(pane).into_iter().collect();
                self.tab_mut(pane).selection = all;
                cx.notify();
            }
            KeyAction::NewFile => self.new_file(pane, window, cx),
            KeyAction::NewFolder => self.new_folder(pane, window, cx),
            KeyAction::Rename => {
                if let Some(p) = anchor {
                    self.begin_rename(pane, p, window, cx);
                }
            }
            KeyAction::CopyPath => {
                if let Some(p) = anchor {
                    cx.write_to_clipboard(ClipboardItem::new_string(p.to_string_lossy().into_owned()));
                }
            }
            KeyAction::Duplicate => {
                if let Some(p) = anchor {
                    self.duplicate_entry(pane, p, cx);
                }
            }
            KeyAction::MakeAlias => {
                if let Some(p) = anchor {
                    self.make_alias(pane, p, cx);
                }
            }
            KeyAction::MakeSymlink => {
                let targets = self.action_targets(pane);
                self.make_symlinks(pane, targets, cx);
            }
            KeyAction::Compress => {
                if let Some(p) = anchor {
                    self.compress_entry(pane, p, cx);
                }
            }
            KeyAction::MoveToTrash => self.request_delete(pane, cx),
            KeyAction::RevealInFinder => {
                if let Some(p) = anchor {
                    let _ = Command::new("open").arg("-R").arg(&p).spawn();
                }
            }
            KeyAction::Open => {
                if let Some(p) = anchor {
                    let is_dir = p.is_dir();
                    self.open_path(pane, p, is_dir, cx);
                }
            }
            KeyAction::SwitchPane => {
                if self.panes.len() > 1 {
                    self.active_pane = (self.active_pane + 1) % self.panes.len();
                    cx.notify();
                }
            }
            KeyAction::Share => {
                let targets = self.action_targets(pane);
                if !targets.is_empty() && self.tab(pane).remote.is_none() {
                    let m = window.mouse_position();
                    if let Some(view) = ns_view_ptr(window) {
                        show_share_picker(view, (f32::from(m.x), f32::from(m.y)), &targets);
                    }
                }
            }
            KeyAction::GetInfo => {
                let targets = self.action_targets(pane);
                if let Some(p) = targets.first() {
                    self.open_get_info(p.clone(), cx);
                }
            }
            KeyAction::BatchRename => {
                let targets = self.action_targets(pane);
                if !targets.is_empty() && self.tab(pane).remote.is_none() {
                    self.open_batch_rename(pane, targets, window, cx);
                }
            }
            KeyAction::Undo => self.undo_last(cx),
            KeyAction::Redo => self.redo_last(cx),
            KeyAction::ToggleHidden => {
                let mut np = prefs();
                np.show_hidden = !np.show_hidden;
                let shown = np.show_hidden;
                self.last_show_hidden = shown;
                apply_prefs(np, cx);
                self.refresh_all_panes(cx);
                self.set_notice(if shown { i18n::s().showing_hidden } else { i18n::s().hiding_hidden }.into(), cx);
            }
            KeyAction::CopyFiles | KeyAction::CutFiles => {
                let targets = self.action_targets(pane);
                if !targets.is_empty() && self.tab(pane).remote.is_none() {
                    let mode = if action == KeyAction::CutFiles { ClipboardMode::Cut } else { ClipboardMode::Copy };
                    self.set_clipboard(mode, targets, cx);
                }
            }
            KeyAction::PasteFiles | KeyAction::PasteMove => {
                let dest = self.paste_destination(pane);
                self.paste_into_pane(pane, dest, action == KeyAction::PasteMove, cx);
            }
            KeyAction::GoParent => {
                if let Some(parent) = self.tab(pane).parent_dir() {
                    let from = self.tab(pane).current_dir.clone();
                    self.navigate_in(pane, parent, cx);
                    self.reveal_in_pane(pane, from, cx);
                }
            }
            KeyAction::OpenNewTab => {
                let recents = self.tab(pane).is_finder_recents();
                if let Some(p) = anchor.filter(|p| p.is_dir() && !(recents && crate::fs_listing::is_macos_package(p))) {
                    self.new_tab_in(pane, cx);
                    self.navigate_in(pane, p, cx);
                }
            }
            KeyAction::Back => self.go_back(pane, cx),
            KeyAction::Forward => self.go_forward(pane, cx),
            KeyAction::DeletePermanently => {
                let targets = self.action_targets(pane);
                if !targets.is_empty() && self.tab(pane).remote.is_none() {
                    self.confirm_delete = Some((pane, targets));
                    self.delete_permanent = true;
                    cx.notify();
                }
            }
            KeyAction::ViewList => self.set_view(pane, ViewMode::List, cx),
            KeyAction::ViewIcons => self.set_view(pane, ViewMode::Icons, cx),
            KeyAction::ViewColumns => self.set_view(pane, ViewMode::Columns, cx),
            KeyAction::ViewGallery => self.set_view(pane, ViewMode::Gallery, cx),
            KeyAction::GoTo => self.begin_path_edit(pane, window, cx),
            KeyAction::NextTab | KeyAction::PrevTab => {
                let n = self.panes[pane].tabs.len();
                if n > 1 {
                    let a = self.panes[pane].active;
                    let next = if action == KeyAction::NextTab { (a + 1) % n } else { (a + n - 1) % n };
                    self.select_tab(pane, next, cx);
                }
            }
            KeyAction::QuickLook => self.quick_look(pane),
            KeyAction::PreviewScrollUp => self.scroll_preview(false, cx),
            KeyAction::PreviewScrollDown => self.scroll_preview(true, cx),
            KeyAction::PreviewZoomIn => self.zoom_pdf(1, cx),
            KeyAction::PreviewZoomOut => self.zoom_pdf(-1, cx),
            KeyAction::PreviewZoomReset => self.zoom_pdf(0, cx),
            KeyAction::Refresh => {
                let dir = self.tab(pane).current_dir.clone();
                if self.tab(pane).remote.is_none() && cloud_kind(&dir).is_some() && cloudctl_path().is_some() {
                    self.cloud_sync(pane, dir, cx);
                } else {
                    self.refresh_pane(pane, cx);
                }
            }
            // Palette editing actions run inside the palette handler, not here.
            KeyAction::PaletteCursorStart
            | KeyAction::PaletteCursorEnd
            | KeyAction::PaletteSelectAll
            | KeyAction::PaletteDeleteToStart
            | KeyAction::PaletteHistoryPrev
            | KeyAction::PaletteHistoryNext => {}
        }
    }

    /// Top-level key handling: Cmd+P toggles; while open, drive the palette.
    pub(super) fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let cmd = ks.modifiers.platform;
        let key = ks.key.as_str();

        if self.fda_prompt {
            if key == "escape" {
                self.fda_prompt = false;
                cx.notify();
            }
            return;
        }
        if self.new_file_dialog.is_some() {
            match key {
                "escape" => self.close_new_file_dialog(cx),
                "enter" => self.submit_new_file_dialog(window, cx),
                "backspace" => {
                    self.field_delete_before(TextField::NewFile, 1);
                    self.check_new_file_name(cx);
                    cx.notify();
                }
                "v" if cmd => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        self.field_insert(TextField::NewFile, &text, cx);
                    }
                }
                _ => {} // Typed characters arrive via the text input handler.
            }
            return;
        }

        if self.confirm_drop_move.is_some() {
            match key {
                "enter" => self.confirm_drop_move_proceed(cx),
                "escape" => { self.confirm_drop_move = None; cx.notify(); }
                _ => {}
            }
            return;
        }
        if self.conflict_dialog.is_some() {
            if key == "escape" {
                self.cancel_conflict_dialog(cx);
            }
            return;
        }

        // A Settings tab has no files to act on: only tab / window shortcuts
        // apply there (Settings' own fields stop the keys they consume).
        if self.active_tab_opt().is_some_and(|t| t.settings) && !self.palette_open {
            if let Some(action) = keymap().action_for(&canon_keystroke(ks)) {
                if matches!(
                    action,
                    KeyAction::CloseTab
                        | KeyAction::NewTab
                        | KeyAction::NextTab
                        | KeyAction::PrevTab
                        | KeyAction::SwitchPane
                        | KeyAction::CommandPalette
                        | KeyAction::ShortcutHelp
                ) {
                    self.run_key_action(action, window, cx);
                }
            }
            return;
        }

        // The first-run SSH prompt: Escape dismisses; clicks pick a mode.
        if self.ssh_ask {
            if key == "escape" {
                self.ssh_ask = false;
                cx.notify();
            }
            return;
        }
        // The Connect-to-Server dialog captures all typing while open.
        if self.server_dialog.is_some() {
            self.handle_server_key(ev, cx);
            return;
        }

        // The New Group dialog captures all typing while open.
        if self.group_dialog.is_some() {
            self.handle_group_key(ev, cx);
            return;
        }

        // The delete-confirmation dialog captures Enter (confirm) / Esc (cancel).
        if self.confirm_delete.is_some() {
            match key {
                "enter" => self.perform_delete(cx),
                "escape" => {
                    self.confirm_delete = None;
                    cx.notify();
                }
                _ => {}
            }
            return;
        }

        // The F1 shortcut reference: typing filters it; F1 / Esc close it.
        if let Some(q) = self.shortcut_help.as_mut() {
            match key {
                "escape" | "f1" => self.shortcut_help = None,
                "backspace" => {
                    q.pop();
                }
                // Typed characters arrive via the text input handler.
                _ => {}
            }
            cx.notify();
            return;
        }
        // The batch-rename dialog captures typing while open.
        if self.batch_rename.is_some() {
            self.handle_batch_key(ev, cx);
            return;
        }
        // Get Info: Esc / Enter / ⌘I close it; other keys are swallowed.
        if self.info_panel.is_some() {
            if matches!(key, "escape" | "enter") || (cmd && key == "i") {
                self.info_panel = None;
                cx.notify();
            }
            return;
        }

        // While an inline rename is active, keys feed the rename field.
        if self.rename.is_some() {
            self.handle_rename_key(ev, cx);
            return;
        }

        // While editing the path bar, keys feed the text field.
        if self.active_tab_opt().is_some_and(|t| t.editing_path.is_some()) {
            self.handle_path_edit_key(ev, cx);
            return;
        }

        // While the in-directory find bar is open, keys feed the filter.
        if self.active_tab_opt().is_some_and(|t| t.find_query.is_some()) {
            self.handle_find_key(ev, cx);
            return;
        }

        // While the terminal input is focused, keys feed it (except Cmd+P, which
        // still opens the palette).
        if self.term_focused && prefs().terminal && !(cmd && key == "p") {
            self.handle_term_key(ev, cx);
            return;
        }

        // An open context menu is modal: arrows navigate, → / ← open and close
        // flyouts, Enter invokes, Esc closes — and every other key is swallowed
        // so keybindings can't fire underneath it.
        if self.context_menu.is_some() {
            self.menu_key(key, window, cx);
            return;
        }

        if key == "escape" && !self.palette_open {
            if self.sort_menu.is_some() || self.sidebar_menu.is_some() {
                self.sort_menu = None;
                self.sidebar_menu = None;
                cx.notify();
                return;
            }
            if self.clear_cut_clipboard(cx) {
                self.set_notice(i18n::s().cut_cancelled.into(), cx);
                return;
            }
        }

        // Dispatch a configured keybinding. When the palette is open only its
        // own toggle acts, so typed characters still reach the query.
        let kc = canon_keystroke(ks);
        if let Some(action) = keymap().action_for(&kc) {
            // Palette editing actions are handled inside the palette block only.
            if !action.is_palette() && (!self.palette_open || action == KeyAction::CommandPalette) {
                self.run_key_action(action, window, cx);
                return;
            }
        }
        if !self.palette_open {
            if !self.has_tabs() { return; }
            // Arrow keys move the selection within the active pane.
            if !cmd {
                let pane = self.active_pane;
                let shift = ks.modifiers.shift;
                let delta = match key {
                    "up" => Some((0, -1)),
                    "down" => Some((0, 1)),
                    "left" => Some((-1, 0)),
                    "right" => Some((1, 0)),
                    _ => None,
                };
                // Keyboard navigation takes over from the mouse: Enter should act
                // on the row the arrows reached, not one the pointer rests on.
                // (Hover is re-armed the next time the pointer enters a row.)
                if delta.is_some() || matches!(key, "home" | "end" | "pageup" | "pagedown") {
                    self.hovered = None;
                }
                let view = self.tab(pane).view;
                let linear = view != ViewMode::Columns;
                // ⇧-arrows extend the selection (List / Icons / Gallery).
                if let (true, true, Some((dx, dy))) = (shift, linear, delta) {
                    let step = if view == ViewMode::Icons { dx + dy * self.icon_cols(pane) as i32 } else { dy };
                    if step != 0 {
                        self.extend_selection(pane, step, cx);
                    }
                    return;
                }
                if let Some((dx, dy)) = delta {
                    self.kb_pivot = None;
                    self.arrow_move(pane, dx, dy, cx);
                    return;
                }
                // Home / End / PgUp / PgDn (⇧ extends), like Strata.
                if linear && matches!(key, "home" | "end" | "pageup" | "pagedown") {
                    let n = self.display_paths(pane).len() as i32;
                    let page = self.page_rows(pane);
                    let step = match key {
                        "home" => -n,
                        "end" => n,
                        "pageup" => -page,
                        _ => page,
                    };
                    if shift {
                        self.extend_selection(pane, step, cx);
                    } else {
                        self.kb_pivot = None;
                        self.arrow_grid(pane, step, cx);
                    }
                    return;
                }
                // ⌫ goes up to the enclosing folder (trash is ⌘⌫).
                if key == "backspace" && !shift {
                    self.run_key_action(KeyAction::GoParent, window, cx);
                    return;
                }
                // Esc clears the selection.
                if key == "escape" {
                    let tab = self.tab_mut(pane);
                    if !tab.selection.is_empty() {
                        tab.selection.clear();
                        self.kb_pivot = None;
                        cx.notify();
                    }
                    return;
                }
                // Type-to-filter: a printable key opens the folder filter
                // with that character (Strata-style). Space is never captured.
                if !ks.modifiers.control && !ks.modifiers.alt && key != "space" {
                    if let Some(ch) = ks.key_char.as_ref().filter(|c| {
                        c.chars().count() == 1 && c.chars().all(|c| !c.is_control() && !c.is_whitespace())
                    }) {
                        let ch = ch.clone();
                        self.open_find(pane, cx);
                        let tab = self.tab_mut(pane);
                        if let Some(q) = tab.find_query.as_mut() {
                            q.push_str(&ch);
                            tab.find_cursor = q.chars().count();
                        }
                        self.recompute_find(pane);
                        cx.notify();
                        return;
                    }
                }
                // Space shows / hides the preview pane (Strata-style);
                // ⇧Space is system Quick Look.
                if key == "space" {
                    if ks.modifiers.shift {
                        self.quick_look(pane);
                    } else {
                        self.toggle_preview(cx);
                    }
                    return;
                }
            }
            // Enter renames the item under the mouse first (point-and-rename),
            // else the focused one (Finder-style; not rebindable). The hover
            // target must still live in that pane's current folder — a stale
            // hover from before a navigation must never rename off-screen.
            if !cmd && key == "enter" && prefs().enter_opens {
                // Opens the keyboard selection (never the item under the mouse).
                self.run_key_action(KeyAction::Open, window, cx);
            } else if !cmd && key == "enter" {
                let hovered = self.hovered.clone().filter(|(hp, p)| {
                    *hp < self.panes.len()
                        && self.tab(*hp).entries.iter().any(|entry| entry.path(&self.tab(*hp).current_dir) == *p)
                        && p.exists()
                });
                if let Some((hpane, p)) = hovered {
                    self.begin_rename(hpane, p, window, cx);
                } else {
                    let pane = self.active_pane;
                    if let Some(sel) = self.tab(pane).anchor.clone() {
                        self.begin_rename(pane, sel, window, cx);
                    }
                }
            }
            // Forward-delete (fn-⌫) still asks to move the selection to Trash.
            if !cmd && key == "delete" {
                self.request_delete(self.active_pane, cx);
            }
            return;
        }

        // Rebindable palette editing actions (resolved against the keymap so
        // they can be changed in Settings › Keybinds). History actions apply
        // only when the palette-history setting is on.
        let km = keymap();
        let end = self.query.chars().count();
        if km.get(KeyAction::PaletteCursorStart) == Some(kc.as_str()) {
            self.query_cursor = 0;
            self.query_anchor = None;
            cx.notify();
            return;
        }
        if km.get(KeyAction::PaletteCursorEnd) == Some(kc.as_str()) {
            self.query_cursor = end;
            self.query_anchor = None;
            cx.notify();
            return;
        }
        if km.get(KeyAction::PaletteSelectAll) == Some(kc.as_str()) {
            if self.query.is_empty() {
                self.query_anchor = None;
            } else {
                self.query_anchor = Some(0);
                self.query_cursor = end;
            }
            cx.notify();
            return;
        }
        if km.get(KeyAction::PaletteDeleteToStart) == Some(kc.as_str()) {
            self.palette_kill_before();
            self.refresh_palette(cx);
            return;
        }
        if prefs().palette_history {
            if km.get(KeyAction::PaletteHistoryPrev) == Some(kc.as_str()) {
                self.palette_history_prev(cx);
                return;
            }
            if km.get(KeyAction::PaletteHistoryNext) == Some(kc.as_str()) {
                self.palette_history_next(cx);
                return;
            }
        }

        // ⌘K toggles the actions panel for the selected file/folder.
        if cmd && key == "k" {
            if self.palette_actions.is_some() {
                self.palette_actions = None;
            } else if !self.palette_action_list().is_empty() {
                self.palette_actions = Some(0);
            }
            cx.notify();
            return;
        }
        // While the actions panel is open, arrows/Enter drive it; anything
        // else closes it and falls through to normal palette handling.
        if let Some(sel) = self.palette_actions {
            let acts = self.palette_action_list();
            let handled = match key {
                "escape" => {
                    self.palette_actions = None;
                    true
                }
                "up" => {
                    self.palette_actions = Some(sel.saturating_sub(1));
                    true
                }
                "down" => {
                    self.palette_actions =
                        Some((sel + 1).min(acts.len().saturating_sub(1)));
                    true
                }
                "enter" => {
                    self.palette_actions = None;
                    if let Some(&(act, _)) = acts.get(sel) {
                        self.run_palette_action(act, cx);
                    }
                    true
                }
                _ => {
                    self.palette_actions = None;
                    false
                }
            };
            cx.notify();
            if handled {
                return;
            }
        }

        match key {
            "escape" => self.close_palette(cx),
            "enter" => self.activate_selection(window, cx),
            "down" => self.move_selection(1, cx),
            "up" => self.move_selection(-1, cx),
            // Left/Right move the text cursor. Option jumps by word; Shift
            // extends the selection (Option+Shift selects a word at a time).
            "left" => self.palette_move_h(true, ks.modifiers.alt, ks.modifiers.shift, cx),
            "right" => self.palette_move_h(false, ks.modifiers.alt, ks.modifiers.shift, cx),
            "backspace" => {
                self.palette_backspace();
                self.refresh_palette(cx);
            }
            "v" if cmd => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    self.palette_insert(text.trim());
                    self.refresh_palette(cx);
                }
            }
            _ => {
                if cmd {
                    return; // ignore other Cmd-combos
                }
                // Characters arrive via the text input handler (so macOS
                // can compose dead keys / IME input); nothing to do here.
            }
        }
    }

    // ----- palette text editing (cursor-aware) -----

    /// Byte offset of char index `i` in the query (or its end).
    fn query_byte(&self, i: usize) -> usize {
        self.query
            .char_indices()
            .nth(i)
            .map(|(b, _)| b)
            .unwrap_or(self.query.len())
    }

    /// The current selection as a sorted `(start, end)` char range, if any.
    fn query_sel(&self) -> Option<(usize, usize)> {
        match self.query_anchor {
            Some(a) if a != self.query_cursor => {
                Some((a.min(self.query_cursor), a.max(self.query_cursor)))
            }
            _ => None,
        }
    }

    /// Delete the selected range (if any), leaving the cursor at its start.
    /// Returns true when a selection was removed. Always clears the anchor.
    fn query_delete_sel(&mut self) -> bool {
        if let Some((lo, hi)) = self.query_sel() {
            let (bl, bh) = (self.query_byte(lo), self.query_byte(hi));
            self.query.replace_range(bl..bh, "");
            self.query_cursor = lo;
            self.query_anchor = None;
            true
        } else {
            self.query_anchor = None;
            false
        }
    }

    /// New cursor char index one step (or one word) left/right of the cursor.
    fn query_h_target(&self, left: bool, word: bool) -> usize {
        let end = self.query.chars().count();
        match (left, word) {
            (true, true) => prev_word_boundary(&self.query, self.query_cursor),
            (true, false) => self.query_cursor.saturating_sub(1),
            (false, true) => next_word_boundary(&self.query, self.query_cursor),
            (false, false) => (self.query_cursor + 1).min(end),
        }
    }

    /// Move (or extend) the palette text cursor. `word` jumps by word,
    /// `select` extends the selection instead of collapsing it.
    fn palette_move_h(&mut self, left: bool, word: bool, select: bool, cx: &mut Context<Self>) {
        if select {
            if self.query_anchor.is_none() {
                self.query_anchor = Some(self.query_cursor);
            }
            self.query_cursor = self.query_h_target(left, word);
            if self.query_anchor == Some(self.query_cursor) {
                self.query_anchor = None;
            }
        } else if let Some((lo, hi)) = self.query_sel() {
            // Plain arrow collapses a selection: char-move to the edge, word-move
            // continues past it.
            self.query_cursor = if word {
                self.query_h_target(left, word)
            } else if left {
                lo
            } else {
                hi
            };
            self.query_anchor = None;
        } else {
            self.query_cursor = self.query_h_target(left, word);
            self.query_anchor = None;
        }
        cx.notify();
    }

    /// Insert `s` at the cursor (replacing the selection first, if any).
    fn palette_insert(&mut self, s: &str) {
        self.query_delete_sel();
        let b = self.query_byte(self.query_cursor);
        self.query.insert_str(b, s);
        self.query_cursor += s.chars().count();
        self.palette_hist_pos = None;
    }

    /// Delete the char before the cursor (or the whole selection).
    fn palette_backspace(&mut self) {
        if self.query_delete_sel() {
            return;
        }
        if self.query_cursor == 0 {
            return;
        }
        let start = self.query_byte(self.query_cursor - 1);
        let end = self.query_byte(self.query_cursor);
        self.query.replace_range(start..end, "");
        self.query_cursor -= 1;
    }

    /// Ctrl+U: delete everything before the cursor, keeping what's after.
    fn palette_kill_before(&mut self) {
        let b = self.query_byte(self.query_cursor);
        self.query.replace_range(0..b, "");
        self.query_cursor = 0;
        self.query_anchor = None;
    }

    /// Up in history mode: step to the previous (older) query.
    fn palette_history_prev(&mut self, cx: &mut Context<Self>) {
        if self.palette_hist.is_empty() {
            return;
        }
        let pos = match self.palette_hist_pos {
            None => self.palette_hist.len() - 1,
            Some(0) => 0,
            Some(p) => p - 1,
        };
        self.palette_hist_pos = Some(pos);
        self.query = self.palette_hist[pos].clone();
        self.query_cursor = self.query.chars().count();
        self.query_anchor = None;
        self.refresh_palette(cx);
    }

    /// Down in history mode: step to the next (newer) query, past the newest
    /// returns to an empty live query.
    fn palette_history_next(&mut self, cx: &mut Context<Self>) {
        match self.palette_hist_pos {
            None => {}
            Some(p) if p + 1 >= self.palette_hist.len() => {
                self.palette_hist_pos = None;
                self.query.clear();
                self.query_cursor = 0;
                self.query_anchor = None;
                self.refresh_palette(cx);
            }
            Some(p) => {
                let np = p + 1;
                self.palette_hist_pos = Some(np);
                self.query = self.palette_hist[np].clone();
                self.query_cursor = self.query.chars().count();
                self.query_anchor = None;
                self.refresh_palette(cx);
            }
        }
    }

    /// Record a submitted query into the palette history (when enabled).
    fn record_palette_history(&mut self) {
        if !prefs().palette_history {
            return;
        }
        let q = self.query.trim().to_string();
        if q.is_empty() {
            return;
        }
        self.palette_hist.retain(|h| h != &q);
        self.palette_hist.push(q);
        let overflow = self.palette_hist.len().saturating_sub(50);
        if overflow > 0 {
            self.palette_hist.drain(0..overflow);
        }
        write_string_list("palette_history.txt", &self.palette_hist);
    }

    pub(super) fn render_palette(&self, cx: &Context<Self>) -> impl IntoElement {
        let t = theme();
        // Fit the list to its content, capped — so there's no empty gray space
        // below a short result set, and it scrolls once it's long.
        let visible = self.palette_items.len().min(PALETTE_MAX_ROWS);
        let list_h = visible as f32 * PALETTE_ROW_H;

        let rows: Vec<AnyElement> = self
            .palette_items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let selected = i == self.selected;
                // Commands get a glyph (gear for Settings); files/dirs get real
                // Finder icons.
                let icon: AnyElement = if matches!(item.action, Action::OpenSettings) {
                    div().text_color(rgb(t.text_muted)).child("⚙").into_any_element()
                } else {
                    let dir_like = item.is_dir || matches!(item.action, Action::CopyDir);
                    icon_element(Path::new(&item.subtitle), dir_like)
                };
                let base = div()
                    .id(("pal", i))
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .h(px(PALETTE_ROW_H))
                    .cursor_pointer();
                let base = if selected {
                    base.bg(rgb(t.selected))
                } else {
                    base.hover(|s| s.bg(rgb(t.hover)))
                };
                base.child(div().flex_none().w(px(18.0)).flex().justify_center().child(icon))
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap_2()
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(rgb(t.text))
                                    .child(highlighted_text(&item.title, &item.title_hl, t.accent)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(rgb(t.text_muted))
                                    .child(highlighted_text(
                                        &item.subtitle,
                                        &item.subtitle_hl,
                                        t.accent,
                                    )),
                            ),
                    )
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.selected = i;
                        this.activate_selection(window, cx);
                    }))
                    .into_any_element()
            })
            .collect();

        // Input line: query with a caret, or a dim placeholder. A selection
        // (whole via Cmd+A, or a word range via Option+Shift+Arrow) is drawn as
        // a highlighted span between the unselected head and tail.
        let input = if self.query.is_empty() {
            div()
                .text_color(rgb(t.text_dim))
                .child(i18n::s().palette_placeholder)
        } else if let Some((lo, hi)) = self.query_sel() {
            let (bl, bh) = (self.query_byte(lo), self.query_byte(hi));
            div()
                .flex()
                .text_color(rgb(t.text))
                .child(div().child(self.query[..bl].to_string()))
                .child(
                    div()
                        .bg(Theme::alpha(t.accent, 0x66))
                        .rounded_sm()
                        .child(self.query[bl..bh].to_string()),
                )
                .child(div().child(self.query[bh..].to_string()))
        } else {
            // Insert a caret bar at the cursor position.
            let cursor = self.query_cursor.min(self.query.chars().count());
            let b = self.query_byte(cursor);
            let (before, after) = self.query.split_at(b);
            div()
                .text_color(rgb(t.text))
                .child(format!("{before}\u{2502}{after}"))
        };

        // What Enter would do to the current selection (footer hint).
        let enter_label = match self.palette_items.get(self.selected).map(|i| &i.action) {
            Some(Action::Open(_, true)) => i18n::s().open_folder,
            Some(Action::Open(_, false)) => i18n::s().open_file,
            Some(Action::NewFolder | Action::NewFromTemplate(_) | Action::NewCustomFile) => i18n::s().create,
            Some(_) => i18n::s().run,
            None => i18n::s().open,
        };
        let has_actions = !self.palette_action_list().is_empty();

        let panel = div()
            .w_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            // Opacity is user-configurable (Settings → Appearance); default is
            // nearly opaque so the palette doesn't read as a confusing overlay.
            .bg(Theme::alpha(t.surface, palette_alpha()))
            .rounded_lg()
            .border_1()
            .border_color(rgb(t.border_strong))
            .shadow_lg()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(rgb(t.border_strong))
                    .child(div().flex_none().text_color(rgb(t.accent)).child("›"))
                    .child(input),
            )
            // Scrollable, height-capped results with a scroll indicator.
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id("palette-results")
                            .h(px(list_h))
                            .overflow_y_scroll()
                            .track_scroll(&self.palette_scroll)
                            .on_scroll_wheel(cx.listener(|_, _: &ScrollWheelEvent, _, cx| {
                                cx.notify()
                            }))
                            .flex()
                            .flex_col()
                            .children(rows),
                    )
                    .children(self.palette_scrollbar_thumb()),
            )
            // Footer: what you can do with the selection.
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_3()
                    .py_1()
                    .border_t_1()
                    .border_color(rgb(t.border_strong))
                    .text_xs()
                    .text_color(rgb(t.text_dim))
                    .child(palette_hint("↩", enter_label))
                    .when(has_actions, |f| f.child(palette_hint("⌘K", i18n::s().actions)))
                    .child(palette_hint("↑↓", i18n::s().navigate))
                    .child(palette_hint("esc", i18n::s().close))
                    // Index status, right-aligned: file results may be
                    // Spotlight-backed (still indexing) or incomplete.
                    .children(
                        match self.index.as_deref() {
                            None => Some(i18n::s().indexing),
                            Some(idx) if idx.partial => Some(i18n::s().partial_index),
                            _ => None,
                        }
                        .map(|note| div().ml_auto().child(note)),
                    ),
            );

        // Wrapper: positions the palette and hosts the ⌘K dropdown OUTSIDE the
        // panel's overflow_hidden, so the menu is never clipped.
        let mut wrap = div().relative().mt(px(90.0)).w(px(680.0)).child(panel);

        // The ⌘K actions panel: drops down from the palette's bottom-right
        // corner (there's always window space below — the palette hugs the top).
        if let Some(sel) = self.palette_actions {
            let acts = self.palette_action_list();
            if !acts.is_empty() {
                let sel = sel.min(acts.len() - 1);
                wrap = wrap.child(
                    div()
                        .absolute()
                        .top(relative(1.0))
                        .right(px(10.0))
                        .mt(px(6.0))
                        .w(px(240.0))
                        .flex()
                        .flex_col()
                        .py_1()
                        .bg(Theme::alpha(t.surface, 0xf7))
                        .rounded_md()
                        .border_1()
                        .border_color(rgb(t.border_strong))
                        .shadow_lg()
                        .children(acts.into_iter().enumerate().map(|(i, (act, label))| {
                            let selected = i == sel;
                            div()
                                .id(("pal-act", i))
                                .px_3()
                                .py_1()
                                .cursor_pointer()
                                .text_color(rgb(t.text))
                                .when(selected, |s| s.bg(rgb(t.selected)))
                                .when(!selected, |s| s.hover(|s| s.bg(rgb(t.hover))))
                                .child(label)
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.palette_actions = None;
                                    this.run_palette_action(act, cx);
                                }))
                                .into_any_element()
                        })),
                );
            }
        }

        // Backdrop covering the window, with the panel near the top.
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0()
            .flex()
            .justify_center()
            // Align to top so the panel hugs its content height instead of
            // stretching to fill the whole window.
            .items_start()
            .bg(rgba(0x00000033))
            // Block scroll/click from reaching the file list behind the palette.
            .occlude()
            .child(wrap)
    }

    // ----- in-directory find (the "/" filter) -----

    /// Open the find bar for a pane, filtering only its current directory.
    fn open_find(&mut self, pane: usize, cx: &mut Context<Self>) {
        self.active_pane = pane;
        let tab = self.tab_mut(pane);
        tab.find_query = Some(String::new());
        tab.find_cursor = 0;
        tab.find_anchor = None;
        self.recompute_find(pane);
        cx.notify();
    }

    /// The find query's selected range (char indices), if any.
    fn find_sel(&self, pane: usize) -> Option<(usize, usize)> {
        let tab = self.tab(pane);
        match tab.find_anchor {
            Some(a) if a != tab.find_cursor => {
                Some((a.min(tab.find_cursor), a.max(tab.find_cursor)))
            }
            _ => None,
        }
    }

    /// Delete the find query's selected range (if any); cursor goes to its start.
    fn find_delete_sel(&mut self, pane: usize) -> bool {
        if let Some((lo, hi)) = self.find_sel(pane) {
            let tab = self.tab_mut(pane);
            if let Some(s) = tab.find_query.as_mut() {
                let (bl, bh) = (char_byte(s, lo), char_byte(s, hi));
                s.replace_range(bl..bh, "");
            }
            tab.find_cursor = lo;
            tab.find_anchor = None;
            true
        } else {
            self.tab_mut(pane).find_anchor = None;
            false
        }
    }

    /// Insert `s` at the find cursor, replacing any selection first.
    fn find_insert(&mut self, pane: usize, s: &str) {
        self.find_delete_sel(pane);
        let tab = self.tab_mut(pane);
        if let Some(buf) = tab.find_query.as_mut() {
            let b = char_byte(buf, tab.find_cursor);
            buf.insert_str(b, s);
            tab.find_cursor += s.chars().count();
        }
    }

    /// Move (or extend) the find text cursor. `word` jumps by word, `select`
    /// extends the selection (Option+Shift selects a word at a time).
    fn find_move_h(&mut self, pane: usize, left: bool, word: bool, select: bool) {
        let tab = self.tab(pane);
        let Some(s) = tab.find_query.clone() else {
            return;
        };
        let end = s.chars().count();
        let cursor = tab.find_cursor.min(end);
        let target = match (left, word) {
            (true, true) => prev_word_boundary(&s, cursor),
            (true, false) => cursor.saturating_sub(1),
            (false, true) => next_word_boundary(&s, cursor),
            (false, false) => (cursor + 1).min(end),
        };
        let sel = self.find_sel(pane);
        let tab = self.tab_mut(pane);
        if select {
            if tab.find_anchor.is_none() {
                tab.find_anchor = Some(cursor);
            }
            tab.find_cursor = target;
            if tab.find_anchor == Some(target) {
                tab.find_anchor = None;
            }
        } else if let Some((lo, hi)) = sel {
            tab.find_cursor = if word {
                target
            } else if left {
                lo
            } else {
                hi
            };
            tab.find_anchor = None;
        } else {
            tab.find_cursor = target;
            tab.find_anchor = None;
        }
    }

    /// Recompute a pane's `find_results`. Empty query shows every entry;
    /// otherwise filters + ranks by similarity (typo-tolerant).
    pub(super) fn recompute_find(&mut self, pane: usize) {
        Self::recompute_tab_find(self.tab_mut(pane));
    }

    /// Refresh the filter results for a tab, including inactive tabs.
    pub(super) fn recompute_tab_find(tab: &mut Tab) {
        let Some(q) = tab.find_query.as_deref() else {
            return;
        };
        let q = q.trim();
        if q.is_empty() {
            tab.find_results = (0..tab.entries.len()).collect();
            return;
        }
        let fq = FilterQuery::parse(q);
        let has_text = !fq.text.is_empty();
        // Content search resolves asynchronously; until its hits for THIS term
        // land, a content: query matches nothing (the spinner-free "searching"
        // state). update_content_search() recomputes when mdfind returns.
        let content_ready = match &fq.content {
            None => None,
            Some(term) => {
                if tab.content_for.as_deref() == Some(term.as_str()) {
                    tab.content_hits.as_ref()
                } else {
                    tab.find_results.clear();
                    return;
                }
            }
        };
        let dir = tab.current_dir.clone();
        let plain = fq.text.clone();

        // Sort order: when a column sort is active OR there's no free text to
        // rank by, keep the list's existing order; otherwise rank by match.
        let keep_order = tab.sort_key != SortKey::None || !has_text;

        let mut scored: Vec<(i32, usize)> = Vec::new();
        for (i, e) in tab.entries.iter().enumerate() {
            if !fq.matches_entry(&e.name, e.is_dir, e.size, e.modified) {
                continue;
            }
            if let Some(hits) = content_ready {
                if !hits.contains(&e.path(&dir)) {
                    continue;
                }
            }
            let score = if has_text {
                match find_score(&plain, &e.name) {
                    Some(s) => s,
                    None => continue,
                }
            } else {
                0
            };
            scored.push((score, i));
        }

        if !keep_order {
            // Best score first; ties → dirs first, then alphabetical.
            let entries = &tab.entries;
            scored.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| entries[b.1].is_dir.cmp(&entries[a.1].is_dir))
                    .then_with(|| {
                        entries[a.1].name.to_lowercase().cmp(&entries[b.1].name.to_lowercase())
                    })
            });
        }
        tab.find_results = scored.into_iter().map(|(_, i)| i).collect();
    }

    /// Kick off (or clear) the Spotlight content search for a pane's filter.
    /// Called whenever the filter text changes. Runs `mdfind` scoped to the
    /// folder off-thread, then recomputes the filtered list.
    fn update_content_search(&mut self, pane: usize, cx: &mut Context<Self>) {
        let term = self
            .tab(pane)
            .find_query
            .as_deref()
            .map(|q| FilterQuery::parse(q).content)
            .unwrap_or(None);

        let Some(term) = term else {
            // No content: operator — drop any stale hits.
            let tab = self.tab_mut(pane);
            if tab.content_for.is_some() {
                tab.content_hits = None;
                tab.content_for = None;
            }
            return;
        };
        // Already resolved for this exact term → nothing to do.
        if self.tab(pane).content_for.as_deref() == Some(term.as_str()) {
            return;
        }
        let tab = self.tab(pane);
        let dir = if tab.is_finder_recents() { home_dir() } else { tab.current_dir.clone() };
        let scroll = tab.scroll_handle.clone();
        let gen = {
            let tab = self.tab_mut(pane);
            tab.content_gen += 1;
            tab.content_gen
        };
        cx.spawn(async move |this, cx| {
            let d = dir.clone();
            let t = term.clone();
            let hits = cx
                .background_spawn(async move { mdfind_content(&d, &t) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.tab_opt(pane).is_none_or(|tab| {
                    tab.content_gen != gen || !std::rc::Rc::ptr_eq(&tab.scroll_handle.0, &scroll.0)
                }) {
                    return;
                }
                let tab = this.tab_mut(pane);
                tab.content_hits = Some(hits);
                tab.content_for = Some(term);
                this.recompute_find(pane);
                cx.notify();
            });
        })
        .detach();
    }

    /// Keystrokes while the find bar is open (acts on the active pane).
    fn handle_find_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let cmd = ks.modifiers.platform;
        let alt = ks.modifiers.alt;
        let shift = ks.modifiers.shift;
        let pane = self.active_pane;
        match ks.key.as_str() {
            "escape" => {
                let tab = self.tab_mut(pane);
                tab.find_query = None;
                tab.find_results.clear();
                tab.content_hits = None;
                tab.content_for = None;
                cx.notify();
            }
            "enter" => {
                // Open the top match: navigate into dirs, open files.
                let tab = self.tab(pane);
                if let Some(&i) = tab.find_results.first() {
                    let entry = &tab.entries[i];
                    let target = entry.path(&tab.current_dir);
                    let is_dir = entry.is_dir;
                    let t = self.tab_mut(pane);
                    t.find_query = None;
                    t.find_results.clear();
                    self.open_path(pane, target, is_dir, cx);
                } else {
                    cx.notify();
                }
            }
            // Cmd+Left/Right jump to start/end (Shift extends); otherwise Left/
            // Right move by char, Option by word, Shift extends the selection.
            "left" => {
                if cmd {
                    let tab = self.tab_mut(pane);
                    if shift && tab.find_anchor.is_none() {
                        tab.find_anchor = Some(tab.find_cursor);
                    }
                    tab.find_cursor = 0;
                    if !shift {
                        tab.find_anchor = None;
                    }
                } else {
                    self.find_move_h(pane, true, alt, shift);
                }
                cx.notify();
            }
            "right" => {
                if cmd {
                    let end = self
                        .tab(pane)
                        .find_query
                        .as_ref()
                        .map_or(0, |s| s.chars().count());
                    let tab = self.tab_mut(pane);
                    if shift && tab.find_anchor.is_none() {
                        tab.find_anchor = Some(tab.find_cursor);
                    }
                    tab.find_cursor = end;
                    if !shift {
                        tab.find_anchor = None;
                    }
                } else {
                    self.find_move_h(pane, false, alt, shift);
                }
                cx.notify();
            }
            "a" if cmd => {
                let end = self
                    .tab(pane)
                    .find_query
                    .as_ref()
                    .map_or(0, |s| s.chars().count());
                let tab = self.tab_mut(pane);
                if end == 0 {
                    tab.find_anchor = None;
                } else {
                    tab.find_anchor = Some(0);
                    tab.find_cursor = end;
                }
                cx.notify();
            }
            "backspace" => {
                if !self.find_delete_sel(pane) {
                    let tab = self.tab_mut(pane);
                    if tab.find_cursor > 0 {
                        if let Some(s) = tab.find_query.as_mut() {
                            let start = char_byte(s, tab.find_cursor - 1);
                            let stop = char_byte(s, tab.find_cursor);
                            s.replace_range(start..stop, "");
                        }
                        tab.find_cursor -= 1;
                    }
                }
                self.recompute_find(pane);
                self.update_content_search(pane, cx);
                cx.notify();
            }
            "c" if cmd => {
                let text = match self.find_sel(pane) {
                    Some((lo, hi)) => self.tab(pane).find_query.as_ref().map(|s| {
                        s[char_byte(s, lo)..char_byte(s, hi)].to_string()
                    }),
                    None => self.tab(pane).find_query.clone(),
                };
                if let Some(text) = text {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }
            "v" if cmd => {
                if let Some(t) = cx.read_from_clipboard().and_then(|i| i.text()) {
                    self.find_insert(pane, t.trim());
                    self.recompute_find(pane);
                    self.update_content_search(pane, cx);
                    cx.notify();
                }
            }
            _ => {
                if cmd {
                    return;
                }
                // Characters arrive via the text input handler (so macOS
                // can compose dead keys / IME input); nothing to do here.
            }
        }
    }

    /// The floating filter box, anchored bottom-right while find is active.
    fn render_find_box(&self, pane: usize, query: &str) -> impl IntoElement {
        let t = theme();
        let tab = self.tab(pane);
        let count = tab.find_results.len();
        // Operator awareness: colour the label when filters are active, and show
        // a "searching…" state while a content: query resolves via Spotlight.
        let fq = FilterQuery::parse(query);
        let filtered = fq.has_local_filters() || fq.content.is_some();
        let content_pending = fq
            .content
            .as_deref()
            .is_some_and(|term| tab.content_for.as_deref() != Some(term));
        // The editable text: placeholder, a highlighted selection span, or the
        // text split around a static caret at the cursor.
        let field = if query.is_empty() {
            div()
                .min_w(px(80.0))
                .text_color(rgb(t.text_dim))
                .child(i18n::s().filter_placeholder)
        } else if let Some((lo, hi)) = self.find_sel(pane) {
            let (bl, bh) = (char_byte(query, lo), char_byte(query, hi));
            div()
                .flex()
                .items_center()
                .min_w(px(80.0))
                .child(div().flex_none().child(query[..bl].to_string()))
                .child(
                    div()
                        .flex_none()
                        .bg(Theme::alpha(t.accent, 0x66))
                        .rounded_sm()
                        .child(query[bl..bh].to_string()),
                )
                .child(div().flex_none().child(query[bh..].to_string()))
        } else {
            let cursor = tab.find_cursor.min(query.chars().count());
            let b = char_byte(query, cursor);
            div()
                .flex()
                .items_center()
                .min_w(px(80.0))
                .child(div().flex_none().child(query[..b].to_string()))
                .child(div().flex_none().w(px(1.5)).h(px(14.0)).bg(rgb(t.text)))
                .child(div().flex_none().child(query[b..].to_string()))
        };
        div()
            .absolute()
            .bottom(px(16.0))
            .right(px(16.0))
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_lg()
            .bg(Theme::alpha(t.surface, 0xf2))
            .border_1()
            .border_color(rgb(t.accent))
            .shadow_lg()
            .text_color(rgb(t.text))
            .child(
                div()
                    .flex_none()
                    .text_color(rgb(if filtered { t.accent } else { t.text_muted }))
                    .child(i18n::s().filter),
            )
            .child(field)
            .child(
                div()
                    .flex_none()
                    .text_color(rgb(t.text_muted))
                    .text_xs()
                    .child(if content_pending {
                        i18n::s().searching.to_string()
                    } else {
                        i18n::fmt_filter_matches(count, tab.entries.len())
                    }),
            )
    }

    /// Bottom-right filter affordance for a pane. When a find is active it shows
    /// the live editable box; otherwise it shows a compact, clickable "Filter"
    /// pill so mouse users can start filtering without pressing "/".
    pub(super) fn render_filter_box(&self, pane: usize, cx: &Context<Self>) -> AnyElement {
        let t = theme();
        match self.tab(pane).find_query.clone() {
            Some(q) => self.render_find_box(pane, &q).into_any_element(),
            // The always-on pill can be hidden in Settings; "/" still opens it.
            None if !prefs().show_filter_button => gpui::Empty.into_any_element(),
            None => div()
                .id(("filter-pill", pane))
                .absolute()
                .bottom(px(16.0))
                .right(px(16.0))
                .flex()
                .items_center()
                .gap_1()
                .px_3()
                .py_1()
                .rounded_lg()
                .cursor_pointer()
                .bg(Theme::alpha(t.surface, 0xe6))
                .border_1()
                .border_color(rgb(t.border_strong))
                .shadow_lg()
                .text_color(rgb(t.text_muted))
                .hover(|s| s.text_color(rgb(t.text)).border_color(rgb(t.accent)))
                .child(div().flex_none().text_xs().child("🔍"))
                .child(div().flex_none().child(i18n::s().filter))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.active_pane = pane;
                    this.open_find(pane, cx);
                    window.focus(&this.focus);
                }))
                .into_any_element(),
        }
    }
}
