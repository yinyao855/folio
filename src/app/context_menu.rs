use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use gpui::{
    anchored, AnyElement, App, ClickEvent, ClipboardItem, Context, div, FontWeight, ImageSource,
    img, MouseButton, point, prelude::*, px, rgb, ScrollHandle, Window,
};

use crate::i18n;
use crate::fs_ops::{archive_suffix, is_image, is_pdf};
use crate::keymap::{KeyAction, keymap, pretty_keystroke};
use crate::macos::{
    apps_for_file, cloud_kind, cloud_provider_name, cloudctl_path, collect_cloud_files, decode_icon,
    discover_script_actions, has_app_icon_cached, icon_tiff, installed_terminals, lookup_app_icon,
    ns_view_ptr, pasteboard_file_paths, removebg_path, script_action_applies,
    show_share_picker, store_app_icon, ScriptAction,
};
use crate::model::{
    ClipboardMode, CloudKind, ContextMenu, menu_layout, MENU_ROW_H, MenuNode, mi, mi_app_icon,
    mi_check, mi_danger, mi_dot, mi_hint, path_label, push_menu_sep, rename_hint, SortKey,
    step_menu_sel, ViewMode,
};
use crate::prefs::prefs;
use crate::templates::{discover_user_templates, ensure_user_templates_dir, NewFileKind};
use crate::theme::{menu_style, theme};
use crate::ui_widgets::{bordered_modal_card, dialog_actions, dialog_button, dialog_cancel_button, modal_backdrop};
use super::Folio;


impl Folio {

    // ----- right-click context menu -----

    pub(crate) fn open_context_menu(&mut self, pane: usize, x: f32, y: f32, target: Option<(PathBuf, bool)>, cx: &mut Context<Self>) {
        self.active_pane = pane.min(self.panes.len() - 1);
        let pane = self.active_pane;
        self.rename = None;
        // Remote (SFTP) tabs get a reduced menu — the local-only actions
        // (Quick Actions, Compress, Tags, aliases, Reveal in Finder…) don't
        // apply to a remote path.
        let nodes = if self.tab(pane).remote.is_some() {
            self.menu_nodes_remote(pane, target.clone())
        } else {
            self.menu_nodes_root(pane, target.clone())
        };
        Self::prewarm_menu_app_icons(&nodes, cx);
        self.context_menu = Some(ContextMenu {
            x,
            y,
            target,
            nodes,
            open_sub: None,
            flyout_scroll: ScrollHandle::new(),
            sel_root: None,
            sel_sub: None,
        });
        cx.notify();
    }

    fn prewarm_menu_app_icons(nodes: &[MenuNode], cx: &mut Context<Self>) {
        fn collect_apps<'a>(nodes: &'a [MenuNode], apps: &mut HashSet<&'a Path>) {
            for node in nodes {
                match node {
                    MenuNode::Item { icon_app: Some(app), .. } => {
                        apps.insert(app.as_path());
                    }
                    MenuNode::Sub { items, .. } => collect_apps(items, apps),
                    _ => {}
                }
            }
        }

        let mut apps = HashSet::new();
        collect_apps(nodes, &mut apps);
        // Fetch with AppKit on the main thread before decoding the batch.
        let jobs: Vec<_> = apps
            .into_iter()
            .filter(|app| !has_app_icon_cached(app))
            .map(|app| (app.to_path_buf(), icon_tiff(app)))
            .collect();
        if jobs.is_empty() {
            return;
        }

        let decoded = cx.background_spawn(async move {
            jobs.into_iter()
                .map(|(app, tiff)| (app, tiff.and_then(|tiff| decode_icon(&tiff))))
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |this, cx| {
            for (app, icon) in decoded.await {
                store_app_icon(&app, icon);
            }
            let _ = this.update(cx, |_, cx| cx.notify());
        })
        .detach();
    }

    pub(super) fn close_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.take().is_some() {
            cx.notify();
        }
    }

    /// Mouse entered a root row: highlight it, and open/close the flyout
    /// (hovering a submenu parent opens it immediately, Finder-style).
    fn menu_hover_root(&mut self, i: usize, cx: &mut Context<Self>) {
        let Some(m) = self.context_menu.as_mut() else { return };
        let want_sub = matches!(m.nodes.get(i), Some(MenuNode::Sub { .. })).then_some(i);
        if m.sel_root == Some(i) && m.sel_sub.is_none() && m.open_sub == want_sub {
            return;
        }
        m.sel_root = Some(i);
        m.sel_sub = None;
        self.menu_hover_gen += 1;
        // A flyout is open and the pointer crossed another row — usually on
        // its way diagonally to the flyout. Highlight the row now but switch
        // the flyout only if the pointer is still there a moment later (the
        // grace period native menus use); reaching the flyout cancels it.
        if m.open_sub.is_some() && m.open_sub != Some(i) {
            let gen = self.menu_hover_gen;
            cx.notify();
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(260)).await;
                let _ = this.update(cx, |this, cx| {
                    if this.menu_hover_gen != gen {
                        return;
                    }
                    if let Some(m) = this.context_menu.as_mut() {
                        if m.sel_root == Some(i) && m.sel_sub.is_none() {
                            m.open_sub = want_sub;
                            m.flyout_scroll.set_offset(point(px(0.0), px(0.0)));
                            cx.notify();
                        }
                    }
                });
            })
            .detach();
            return;
        }
        if m.open_sub != want_sub {
            m.flyout_scroll.set_offset(point(px(0.0), px(0.0)));
        }
        m.open_sub = want_sub;
        cx.notify();
    }

    /// Mouse entered a flyout row: it's the target, so the flyout's parent
    /// stays the highlighted root row and any pending switch is cancelled.
    fn menu_hover_sub(&mut self, j: usize, cx: &mut Context<Self>) {
        let Some(m) = self.context_menu.as_mut() else { return };
        if m.sel_sub == Some(j) && m.sel_root == m.open_sub {
            return;
        }
        m.sel_sub = Some(j);
        m.sel_root = m.open_sub;
        self.menu_hover_gen += 1;
        cx.notify();
    }

    /// Run the action behind a row (`sub` addresses into the open flyout).
    fn menu_invoke(&mut self, root: usize, sub: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let op = {
            let Some(m) = self.context_menu.as_ref() else { return };
            let node = match (m.nodes.get(root), sub) {
                (Some(MenuNode::Sub { items, .. }), Some(j)) => items.get(j),
                (node, None) => node,
                _ => None,
            };
            match node {
                Some(MenuNode::Item { on, .. }) => on.clone(),
                _ => return,
            }
        };
        op(self, window, cx);
    }

    /// Keyboard navigation while the context menu is open (it's modal: every
    /// key is swallowed). Arrows move, → opens a flyout, ← returns, Enter
    /// invokes, Esc closes.
    pub(super) fn menu_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        match key {
            "escape" => self.close_context_menu(cx),
            "down" | "up" => {
                let delta: isize = if key == "down" { 1 } else { -1 };
                if let Some(m) = self.context_menu.as_mut() {
                    if m.sel_sub.is_some() {
                        if let Some(MenuNode::Sub { items, .. }) =
                            m.open_sub.and_then(|i| m.nodes.get(i))
                        {
                            m.sel_sub = step_menu_sel(items, m.sel_sub, delta);
                            if let Some(j) = m.sel_sub {
                                m.flyout_scroll.scroll_to_item(j);
                            }
                        }
                    } else {
                        m.sel_root = step_menu_sel(&m.nodes, m.sel_root, delta);
                        // Moving in the root closes any open flyout.
                        m.open_sub = None;
                    }
                    cx.notify();
                }
            }
            "right" => {
                if let Some(m) = self.context_menu.as_mut() {
                    if let Some(i) = m.sel_root {
                        if let Some(MenuNode::Sub { items, .. }) = m.nodes.get(i) {
                            m.open_sub = Some(i);
                            m.sel_sub = step_menu_sel(items, None, 1);
                            if let Some(j) = m.sel_sub {
                                m.flyout_scroll.scroll_to_item(j);
                            }
                            cx.notify();
                        }
                    }
                }
            }
            "left" => {
                if let Some(m) = self.context_menu.as_mut() {
                    if m.open_sub.is_some() {
                        m.open_sub = None;
                        m.sel_sub = None;
                        cx.notify();
                    }
                }
            }
            "enter" => {
                let hit = self.context_menu.as_ref().and_then(|m| {
                    let root = m.sel_root?;
                    match (m.nodes.get(root)?, m.sel_sub) {
                        (MenuNode::Sub { .. }, None) => Some((root, None, true)),
                        (MenuNode::Sub { .. }, Some(j)) => Some((root, Some(j), false)),
                        (MenuNode::Item { .. }, _) => Some((root, None, false)),
                        _ => None,
                    }
                });
                match hit {
                    // Enter on a submenu parent opens it, like →.
                    Some((_, None, true)) => self.menu_key("right", window, cx),
                    Some((root, sub, false)) => self.menu_invoke(root, sub, window, cx),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    // ----- shortcut reference (F1) -----

    /// Every shortcut: the live keymap (so it reflects rebinding) plus the
    /// fixed browsing keys. Typing filters by action or key.
    pub(super) fn render_shortcut_help(&self, cx: &Context<Self>) -> impl IntoElement {
        let t = theme();
        let q = self.shortcut_help.clone().unwrap_or_default().to_lowercase();
        let km = keymap();
        let mut rows: Vec<(String, String)> = KeyAction::ALL
            .iter()
            .filter(|a| !a.is_palette())
            .filter_map(|a| km.get(*a).map(|b| (a.label().to_string(), pretty_keystroke(b))))
            .collect();
        let quick_first = prefs().space_preview == crate::prefs::SpacePreviewMode::QuickLook;
        let (inspector_key, quick_key) = if quick_first {
            (i18n::s().shift_space_key, i18n::s().space_key)
        } else {
            (i18n::s().space_key, i18n::s().shift_space_key)
        };
        rows.extend(
            [
                (i18n::s().move_selection, "↑ ↓ ← →"),
                (i18n::s().extend_selection, i18n::s().shift_arrows),
                (i18n::s().first_last_item, "Home / End"),
                (i18n::s().page_up_down, "PgUp / PgDn"),
                (i18n::s().toggle_preview, inspector_key),
                (i18n::s().system_quick_look, quick_key),
                if prefs().enter_opens { (i18n::s().open_selection, "↩") } else { (i18n::s().rename, "↩") },
                (i18n::s().enclosing_folder, "⌫"),
                (i18n::s().move_to_trash, "fn ⌫"),
                (i18n::s().clear_selection, "Esc"),
                (i18n::s().filter_this_folder, i18n::s().type_any_letter),
                (i18n::s().palette_result_actions, i18n::s().palette_result_keys),
            ]
            .iter()
            .map(|(a, k)| (a.to_string(), k.to_string())),
        );
        rows.retain(|(a, k)| q.is_empty() || a.to_lowercase().contains(&q) || k.to_lowercase().contains(&q));
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        let list = div()
            .id("shortcut-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .children(rows.into_iter().map(|(action, keys)| {
                div()
                    .flex()
                    .items_center()
                    .h(px(26.0))
                    .px_2()
                    .rounded_md()
                    .hover(|s| s.bg(rgb(t.hover)))
                    .child(div().flex_1().min_w_0().truncate().text_color(rgb(t.text)).child(action))
                    .child(
                        div()
                            .flex_none()
                            .px_1p5()
                            .rounded_sm()
                            .bg(rgb(t.hover))
                            .text_xs()
                            .text_color(rgb(t.text_muted))
                            .child(keys),
                    )
            }));
        modal_backdrop(cx.listener(|this, _, _, cx| {
            this.shortcut_help = None;
            cx.notify();
        }))
        .child(
            div()
                .w(px(520.0))
                .h(px(560.0))
                .flex()
                .flex_col()
                .gap_3()
                .p_5()
                .rounded_lg()
                .bg(rgb(t.surface))
                .border_1()
                .border_color(rgb(t.border_strong))
                .shadow_lg()
                .text_sm()
                .on_mouse_down(MouseButton::Left, |_, _, cx: &mut App| cx.stop_propagation())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .child(div().flex_1().text_color(rgb(t.text)).font_weight(FontWeight::SEMIBOLD).child(i18n::s().shortcut_help))
                        .child(div().text_xs().text_color(rgb(t.text_dim)).child(i18n::s().shortcut_help_hint)),
                )
                .child(
                    div()
                        .h(px(26.0))
                        .px_2()
                        .flex()
                        .items_center()
                        .rounded_md()
                        .bg(rgb(t.bg))
                        .border_1()
                        .border_color(rgb(t.border_strong))
                        .text_color(rgb(if q.is_empty() { t.text_dim } else { t.text }))
                        .child(if q.is_empty() { i18n::s().type_to_filter.to_string() } else { q.clone() }),
                )
                .child(list),
        )
    }

    /// Build the context-menu tree for a local tab. `target` is the
    /// right-clicked entry (`None` = the background of the folder).
    fn menu_nodes_root(&self, pane: usize, target: Option<(PathBuf, bool)>) -> Vec<MenuNode> {
        let mut nodes: Vec<MenuNode> = Vec::new();
        let recents = self.tab(pane).is_finder_recents();
        if recents && target.is_none() {
            let s = i18n::s();
            return vec![
                mi_hint(s.refresh, "⌘R", move |this, _, cx| {
                    this.close_context_menu(cx);
                    this.refresh_pane(pane, cx);
                }),
                MenuNode::Sub { label: s.view_menu.into(), items: self.view_nodes(pane) },
                MenuNode::Sub {
                    label: s.sort_by.into(),
                    items: SortKey::ALL.iter().map(|&key| {
                        mi_check(key.label(), self.tab(pane).sort_key == key, move |this, _, cx| {
                            this.close_context_menu(cx);
                            this.set_sort(pane, key, cx);
                        })
                    }).collect(),
                },
                mi_check(s.group_by_kind, prefs().group_by_kind, |this, _, cx| {
                    this.close_context_menu(cx);
                    this.toggle_group_by_kind(cx);
                }),
            ];
        }
        let paste_n = pasteboard_file_paths().len();
        let on_background = target.is_none();
        if let Some((path, is_dir)) = target {
            // Clicking inside a multi-selection acts on the whole selection
            // (Finder semantics); clicking outside it acts on just that item.
            let sel = &self.tab(pane).selection;
            let targets: Vec<PathBuf> = if sel.len() > 1 && sel.contains(&path) {
                let mut v: Vec<PathBuf> = sel.iter().cloned().collect();
                v.sort();
                v
            } else {
                vec![path.clone()]
            };
            let n = targets.len();
            let many = n > 1;

            // --- open / preview ---
            {
                let ts = targets.clone();
                let label = if many { i18n::fmt_open_items(n) } else { i18n::s().open.to_string() };
                nodes.push(mi(label, move |this, _, cx| {
                    this.close_context_menu(cx);
                    if ts.len() == 1 {
                        this.open_path(pane, ts[0].clone(), is_dir, cx);
                    } else {
                        // Multi-open goes through LaunchServices, like Finder.
                        for p in &ts {
                            let _ = Command::new("open").arg(p).spawn();
                        }
                    }
                }));
            }
            if is_dir && !many {
                let dir = path.clone();
                nodes.push(mi(i18n::s().open_in_new_window, move |this, _, cx| {
                    this.close_context_menu(cx);
                    let dir = dir.clone();
                    cx.defer(move |cx| crate::open_folio_window(Some(dir), false, cx));
                }));
            }
            if !many {
                nodes.push(MenuNode::Sub {
                    label: i18n::s().open_with.into(),
                    items: self.open_with_nodes(&path),
                });
            }
            {
                let clicked = path.clone();
                let label = if many { i18n::fmt_quick_look_items(n) } else { i18n::s().quick_look.to_string() };
                let shortcut = if prefs().space_preview == crate::prefs::SpacePreviewMode::QuickLook { "␣" } else { "⇧␣" };
                nodes.push(mi_hint(label, shortcut, move |this, window, cx| {
                    this.close_context_menu(cx);
                    if !this.tab(pane).selection.contains(&clicked) {
                        this.select_entry(pane, clicked.clone(), cx);
                    }
                    this.quick_look(pane, window, cx);
                }));
            }
            push_menu_sep(&mut nodes);

            // --- cloud + type-specific (single target only) ---
            if !many {
                // Cloud storage: download-on-demand / free up space. Offered for
                // files/folders in a cloud store, when the helper is present.
                if let (Some(kind), true) = (cloud_kind(&path), cloudctl_path().is_some()) {
                    if is_dir {
                        let p = path.clone();
                        nodes.push(mi(i18n::s().sync_now, move |this, _, cx| {
                            this.cloud_sync(pane, p.clone(), cx);
                        }));
                    }
                    let has_online = collect_cloud_files(&path, true, 1).len() == 1;
                    let has_local = collect_cloud_files(&path, false, 1).len() == 1;
                    if has_online {
                        let label = if is_dir { i18n::s().download_contents } else { i18n::s().download_now };
                        let p = path.clone();
                        nodes.push(mi(label, move |this, _, cx| {
                            this.cloud_download(pane, p.clone(), cx);
                        }));
                    }
                    // Eviction is iCloud-only here (third-party is provider-driven).
                    if has_local && kind == CloudKind::ICloud {
                        let label = if is_dir { i18n::s().free_up_folder_space } else { i18n::s().free_up_space };
                        let p = path.clone();
                        nodes.push(mi(label, move |this, _, cx| {
                            this.cloud_evict(pane, p.clone(), cx);
                        }));
                    }
                }
                // Type-specific actions, Finder-style: archives extract in
                // place, app bundles reveal their contents.
                if archive_suffix(&path).is_some() {
                    let p = path.clone();
                    nodes.push(mi(i18n::s().extract_here, move |this, _, cx| {
                        this.close_context_menu(cx);
                        this.extract_archive(pane, p.clone(), cx);
                    }));
                }
                if is_dir && path.extension().is_some_and(|e| e == "app") {
                    let p = path.clone();
                    nodes.push(mi(i18n::s().show_package_contents, move |this, _, cx| {
                        this.close_context_menu(cx);
                        this.navigate_in(pane, p.clone(), cx);
                    }));
                }
            }

            // User script actions that apply to the clicked item; they receive
            // the whole selection as arguments.
            if prefs().script_actions {
                let fname = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let acts: Vec<ScriptAction> = discover_script_actions()
                    .into_iter()
                    .filter(|a| script_action_applies(a, &fname, is_dir))
                    .collect();
                for a in acts.into_iter().take(12) {
                    let script = a.path.clone();
                    let ts = targets.clone();
                    nodes.push(mi(a.name, move |this, _, cx| {
                        this.close_context_menu(cx);
                        this.run_script_action(pane, script.clone(), ts.clone(), cx);
                    }));
                }
            }
            push_menu_sep(&mut nodes);

            // --- clipboard ---
            {
                let ts = targets.clone();
                let label = if many { i18n::fmt_copy_items(n) } else { i18n::s().copy.to_string() };
                nodes.push(mi(label, move |this, _, cx| {
                    this.close_context_menu(cx);
                    this.set_clipboard(ClipboardMode::Copy, ts.clone(), cx);
                }));
            }
            {
                let ts = targets.clone();
                nodes.push(mi_hint(i18n::s().cut, "⌘X", move |this, _, cx| {
                    this.close_context_menu(cx);
                    this.set_clipboard(ClipboardMode::Cut, ts.clone(), cx);
                }));
            }
            {
                let ts = targets.clone();
                let label = if many { i18n::s().copy_paths } else { i18n::s().copy_path };
                nodes.push(mi(label, move |this, _, cx| {
                    let text = ts
                        .iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join("\n");
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    this.close_context_menu(cx);
                }));
            }
            if !many && is_dir && paste_n > 0 {
                let d = path.clone();
                let label = i18n::fmt_paste_label(paste_n, true);
                nodes.push(mi(label, move |this, _, cx| {
                    this.close_context_menu(cx);
                    this.paste_into_pane(pane, d.clone(), false, cx);
                }));
            }
            push_menu_sep(&mut nodes);

            // --- file ops ---
            if !many {
                let p = path.clone();
                nodes.push(mi_hint(i18n::s().rename, rename_hint(), move |this, window, cx| {
                    this.close_context_menu(cx);
                    this.begin_rename(pane, p.clone(), window, cx);
                }));
            }
            {
                let ts = targets.clone();
                let label = if many { i18n::fmt_duplicate_items(n) } else { i18n::s().duplicate.to_string() };
                nodes.push(mi(label, move |this, _, cx| {
                    this.close_context_menu(cx);
                    for p in &ts {
                        this.duplicate_entry(pane, p.clone(), cx);
                    }
                }));
            }
            if !many {
                let p = path.clone();
                nodes.push(mi(i18n::s().make_alias, move |this, _, cx| {
                    this.close_context_menu(cx);
                    this.make_alias(pane, p.clone(), cx);
                }));
            }
            if self.tab(pane).remote.is_none() {
                let ts = targets.clone();
                let label = match (self.symlink_dest(pane).is_some(), many) {
                    (true, false) => i18n::s().make_symlink_other_pane.to_string(),
                    (true, true) => i18n::fmt_symlinks_other_pane(n),
                    (false, false) => i18n::s().make_symlink.to_string(),
                    (false, true) => i18n::fmt_symlinks(n),
                };
                nodes.push(mi(label, move |this, _, cx| {
                    this.close_context_menu(cx);
                    this.make_symlinks(pane, ts.clone(), cx);
                }));
            }
            {
                let ts = targets.clone();
                let label = if many { i18n::fmt_compress_items(n) } else { i18n::s().compress.to_string() };
                nodes.push(mi(label, move |this, _, cx| {
                    this.close_context_menu(cx);
                    this.compress_targets(pane, ts.clone(), cx);
                }));
            }
            {
                // The native share popover (AirDrop, Messages, Mail, Notes, …),
                // anchored where the menu was opened — same as Finder's Share….
                let ts = targets.clone();
                nodes.push(mi(i18n::s().share, move |this, window, cx| {
                    let at = this.context_menu.as_ref().map(|m| (m.x, m.y)).unwrap_or_default();
                    this.close_context_menu(cx);
                    if let Some(view) = ns_view_ptr(window) {
                        show_share_picker(view, at, &ts);
                    }
                }));
            }
            if !many {
                let p = path.clone();
                nodes.push(mi(i18n::s().get_info, move |this, _, cx| {
                    this.open_get_info(p.clone(), cx);
                }));
            } else {
                let ts = targets.clone();
                nodes.push(mi(i18n::fmt_rename_items(n), move |this, window, cx| {
                    this.open_batch_rename(pane, ts.clone(), window, cx);
                }));
            }
            // Split view: send the selection straight to the other pane's folder.
            if self.panes.len() > 1 {
                let other = 1 - pane.min(1);
                let other_tab = self.tab(other);
                if other_tab.remote.is_none() && !other_tab.is_finder_recents() {
                    let dest = other_tab.current_dir.clone();
                    let where_ = path_label(&dest);
                    let (ts, d) = (targets.clone(), dest.clone());
                    nodes.push(mi(i18n::fmt_copy_to(&where_), move |this, _, cx| {
                        this.close_context_menu(cx);
                        this.copy_items(d.clone(), ts.clone(), cx);
                    }));
                    let (ts, d) = (targets.clone(), dest);
                    nodes.push(mi(i18n::fmt_move_to(&where_), move |this, _, cx| {
                        this.close_context_menu(cx);
                        this.move_items(d.clone(), ts.clone(), cx);
                    }));
                }
            }
            if recents {
                let p = path.clone();
                nodes.push(mi(i18n::s().show_in_enclosing_folder, move |this, _, cx| {
                    this.close_context_menu(cx);
                    if let Some(parent) = p.parent() {
                        this.navigate_in(pane, parent.to_owned(), cx);
                        this.reveal_in_pane(pane, p.clone(), cx);
                    }
                }));
            }
            if !many {
                let p = path.clone();
                nodes.push(mi(i18n::s().reveal_in_finder, move |this, _, cx| {
                    this.close_context_menu(cx);
                    let _ = Command::new("open").arg("-R").arg(&p).spawn();
                }));
                let p = path.clone();
                let already = self.bookmarks.iter().any(|b| b == &p);
                let label = if already { i18n::s().remove_bookmark } else { i18n::s().add_to_bookmarks };
                nodes.push(mi(label, move |this, _, cx| {
                    this.close_context_menu(cx);
                    if already {
                        this.remove_bookmark(&p, cx);
                    } else {
                        this.bookmark_path(p.clone(), cx);
                    }
                }));
                // "Add to Group ▸" (only when groups are enabled and exist).
                if prefs().groups_enabled && !self.groups.is_empty() {
                    nodes.push(MenuNode::Sub {
                        label: i18n::s().add_to_group.into(),
                        items: self.add_to_group_nodes(&path),
                    });
                }
            }
            push_menu_sep(&mut nodes);

            // --- tags / actions ---
            nodes.push(MenuNode::Sub {
                label: i18n::s().tags.into(),
                items: self.tags_nodes(pane, &targets),
            });
            if !many {
                nodes.push(MenuNode::Sub {
                    label: i18n::s().quick_actions.into(),
                    items: self.quick_actions_nodes(pane, &path),
                });
                nodes.push(MenuNode::Sub {
                    label: i18n::s().services.into(),
                    items: self.services_nodes(&path, is_dir),
                });
            }
            push_menu_sep(&mut nodes);

            // --- destructive, at the bottom like Finder ---
            {
                let ts = targets.clone();
                let label = if many { i18n::fmt_trash_items(n) } else { i18n::s().move_to_trash.to_string() };
                nodes.push(mi_danger(label, Some("⌫"), move |this, _, cx| {
                    this.close_context_menu(cx);
                    this.trash_items(pane, &ts, cx);
                }));
            }
            if !recents { push_menu_sep(&mut nodes); }
        } else if paste_n > 0 {
            let label = i18n::fmt_paste_label(paste_n, false);
            nodes.push(mi(label, move |this, _, cx| {
                this.close_context_menu(cx);
                let dir = this.tab(pane).current_dir.clone();
                this.paste_into_pane(pane, dir, false, cx);
            }));
            push_menu_sep(&mut nodes);
        }
        // Background of a cloud folder: ask the provider to sync it.
        if on_background {
            let dir = self.tab(pane).current_dir.clone();
            if cloud_kind(&dir).is_some() && cloudctl_path().is_some() {
                let label = i18n::fmt_sync_with(&cloud_provider_name(&dir));
                nodes.push(mi(label, move |this, _, cx| {
                    this.cloud_sync(pane, dir.clone(), cx);
                }));
                push_menu_sep(&mut nodes);
            }
        }
        if !recents {
            nodes.push(mi_hint(i18n::s().new_folder, "⇧⌘N", move |this, window, cx| {
                this.close_context_menu(cx);
                this.new_folder(pane, window, cx);
            }));
            nodes.push(MenuNode::Sub {
                label: i18n::s().new_file.into(),
                items: self.new_file_nodes(pane),
            });
        }
        nodes
    }

    fn new_file_nodes(&self, pane: usize) -> Vec<MenuNode> {
        let s = i18n::s();
        let mut nodes = Vec::from(NewFileKind::ALL.map(|kind| {
            let label = format!("{} (.{})", kind.label(), kind.ext());
            mi(label, move |this, window, cx| {
                this.close_context_menu(cx);
                this.new_file_from_template(pane, kind, window, cx);
            })
        }));
        nodes.push(MenuNode::Sep);
        nodes.push(mi(s.new_custom_file, move |this, window, cx| {
            this.close_context_menu(cx);
            this.open_new_file_dialog(pane, window, cx);
        }));
        let templates = discover_user_templates();
        if !templates.is_empty() {
            nodes.push(MenuNode::Sep);
            nodes.extend(templates.into_iter().map(|template| {
                mi(template.label, move |this, window, cx| {
                    this.close_context_menu(cx);
                    this.new_file_from_user_template(pane, template.path.clone(), window, cx);
                })
            }));
        }
        nodes.push(MenuNode::Sep);
        nodes.push(mi(s.open_templates_folder, move |this, _, cx| {
            this.close_context_menu(cx);
            if let Some(dir) = ensure_user_templates_dir() {
                this.new_tab_in(pane, cx);
                this.navigate_in(pane, dir, cx);
            } else {
                this.set_notice(i18n::s().open_templates_failed.into(), cx);
            }
        }));
        nodes
    }

    /// The right-click menu for a remote (SFTP) tab: only actions that work
    /// over the network.
    fn menu_nodes_remote(&self, pane: usize, target: Option<(PathBuf, bool)>) -> Vec<MenuNode> {
        let mut nodes: Vec<MenuNode> = Vec::new();
        if let Some((path, is_dir)) = target {
            let p = path.clone();
            let label = if is_dir { i18n::s().open } else { i18n::s().open_download };
            nodes.push(mi(label, move |this, _, cx| {
                this.close_context_menu(cx);
                this.open_path(pane, p.clone(), is_dir, cx);
            }));
            if is_dir {
                let dir = path.clone();
                let server = self.tab(pane).remote.clone();
                nodes.push(mi(i18n::s().open_in_new_window, move |this, _, cx| {
                    this.close_context_menu(cx);
                    let dir = dir.clone();
                    let server = server.clone();
                    cx.defer(move |cx| crate::build_folio_window(Some(dir), server, false, cx));
                }));
            }
            if !is_dir {
                let p = path.clone();
                nodes.push(mi(i18n::s().download_to_downloads, move |this, _, cx| {
                    this.close_context_menu(cx);
                    this.download_remote(pane, p.clone(), None, false, cx);
                }));
            }
            nodes.push(MenuNode::Sep);
            let p = path.clone();
            nodes.push(mi_hint(i18n::s().rename, rename_hint(), move |this, window, cx| {
                this.close_context_menu(cx);
                this.begin_rename(pane, p.clone(), window, cx);
            }));
            let p = path.clone();
            nodes.push(mi(i18n::s().copy_path, move |this, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(p.to_string_lossy().into_owned()));
                this.close_context_menu(cx);
            }));
            nodes.push(MenuNode::Sep);
            let p = path.clone();
            nodes.push(mi_danger(i18n::s().delete_from_server, Some("⌫"), move |this, _, cx| {
                this.close_context_menu(cx);
                this.confirm_delete = Some((pane, vec![p.clone()]));
                this.delete_permanent = false;
                cx.notify();
            }));
            nodes.push(MenuNode::Sep);
        }
        nodes.push(mi(i18n::s().new_folder, move |this, window, cx| {
            this.close_context_menu(cx);
            this.new_folder(pane, window, cx);
        }));
        nodes.push(mi(i18n::s().new_file, move |this, window, cx| {
            this.close_context_menu(cx);
            this.new_file(pane, window, cx);
        }));
        nodes
    }

    /// "Open With" flyout — apps that can open the target (via LaunchServices).
    fn open_with_nodes(&self, path: &Path) -> Vec<MenuNode> {
        let apps = apps_for_file(path);
        if apps.is_empty() {
            return vec![MenuNode::Disabled(i18n::s().no_applications.into())];
        }
        apps.into_iter()
            .map(|(name, app, is_default)| {
                let p = path.to_path_buf();
                mi_app_icon(
                    i18n::fmt_open_with_default(&name, is_default),
                    app.clone(),
                    move |this, _, cx| {
                        this.open_with(&app, &p, cx);
                    },
                )
            })
            .collect()
    }

    /// "Add to Group" flyout — one row per group, ✓ when already a member.
    fn add_to_group_nodes(&self, path: &Path) -> Vec<MenuNode> {
        if self.groups.is_empty() {
            return vec![MenuNode::Disabled(i18n::s().no_groups.into())];
        }
        self.groups
            .iter()
            .enumerate()
            .map(|(i, g)| {
                let p = path.to_path_buf();
                let has = g.paths.contains(&p);
                mi_check(g.name.clone(), has, move |this, _, cx| {
                    this.close_context_menu(cx);
                    this.add_to_group(i, p.clone(), cx);
                })
            })
            .collect()
    }

    /// "Tags" flyout — Finder color labels, applied to the whole selection.
    fn tags_nodes(&self, pane: usize, targets: &[PathBuf]) -> Vec<MenuNode> {
        // (name, color dot, Finder label index)
        let tags: &[(&str, u32, u8)] = &[
            (i18n::s().none, 0x6b6b73, 0),
            (i18n::s().red, 0xff5f57, 6),
            (i18n::s().orange, 0xff9f0a, 7),
            (i18n::s().yellow, 0xffd60a, 5),
            (i18n::s().green, 0x34c759, 2),
            (i18n::s().blue, 0x0a84ff, 4),
            (i18n::s().purple, 0xbf5af0, 3),
            (i18n::s().gray, 0x8e8e93, 1),
        ];
        tags.iter()
            .map(|&(name, color, label)| {
                let ts = targets.to_vec();
                mi_dot(name, color, move |this, _, cx| {
                    for p in &ts {
                        this.set_tag(pane, p.clone(), label, cx);
                    }
                })
            })
            .collect()
    }

    /// "Quick Actions" flyout — image/PDF operations via built-in tools.
    fn quick_actions_nodes(&self, pane: usize, path: &Path) -> Vec<MenuNode> {
        let mut items: Vec<MenuNode> = Vec::new();
        let img = is_image(path);
        let pdf = is_pdf(path);

        if img {
            let p = path.to_path_buf();
            items.push(mi(i18n::s().rotate_left, move |this, _, cx| {
                this.rotate_image(pane, p.clone(), -90, cx);
            }));
            let p = path.to_path_buf();
            items.push(mi(i18n::s().rotate_right, move |this, _, cx| {
                this.rotate_image(pane, p.clone(), 90, cx);
            }));
        }
        if img || pdf {
            let p = path.to_path_buf();
            items.push(mi(i18n::s().markup, move |this, _, cx| {
                this.close_context_menu(cx);
                let _ = Command::new("open").arg("-a").arg("Preview").arg(&p).spawn();
            }));
        }
        if img {
            let p = path.to_path_buf();
            items.push(mi(i18n::s().create_pdf, move |this, _, cx| {
                this.convert_image(pane, p.clone(), "pdf", "pdf", cx);
            }));
            // Convert Image to … (sips formats).
            for (label, fmt, ext) in [
                (i18n::s().convert_jpeg, "jpeg", "jpg"),
                (i18n::s().convert_png, "png", "png"),
                (i18n::s().convert_heic, "heic", "heic"),
            ] {
                let (fmt, ext) = (fmt.to_string(), ext.to_string());
                let p = path.to_path_buf();
                items.push(mi(label, move |this, _, cx| {
                    this.convert_image(pane, p.clone(), &fmt, &ext, cx);
                }));
            }
            // Remove Background (native Vision helper, if compiled in).
            if removebg_path().is_some() {
                let p = path.to_path_buf();
                items.push(mi(i18n::s().remove_background, move |this, _, cx| {
                    this.remove_background(pane, p.clone(), cx);
                }));
            }
        }
        if items.is_empty() {
            items.push(MenuNode::Disabled(i18n::s().no_quick_actions.into()));
        }
        items
    }

    /// "Services" flyout — a useful, implementable subset of Finder's services.
    fn services_nodes(&self, path: &Path, is_dir: bool) -> Vec<MenuNode> {
        let mut items: Vec<MenuNode> = Vec::new();
        if is_image(path) {
            let p = path.to_path_buf();
            items.push(mi(i18n::s().desktop_picture, move |this, _, cx| {
                this.set_desktop_picture(p.clone(), cx);
            }));
        }
        // "Open in <terminal>" — opens the folder (or the file's folder).
        let dir = if is_dir {
            path.to_path_buf()
        } else {
            path.parent().map(Path::to_path_buf).unwrap_or_else(|| path.to_path_buf())
        };
        for (name, app) in installed_terminals() {
            let d = dir.clone();
            items.push(mi(i18n::fmt_open_in(name), move |this, _, cx| {
                this.close_context_menu(cx);
                let _ = Command::new("open").arg("-a").arg(&app).arg(&d).spawn();
            }));
        }
        if items.is_empty() {
            items.push(MenuNode::Disabled(i18n::s().no_services.into()));
        }
        items
    }

    /// One row of the context menu. `sub` is `None` for root-panel rows,
    /// `Some(j)` for the j-th row of the open flyout under root index `root`.
    fn menu_row(&self, node: &MenuNode, selected: bool, root: usize, sub: Option<usize>, cx: &Context<Self>) -> AnyElement {
        let t = theme();
        // Flyout rows are scoped to their own panel ID.
        let idx = sub.unwrap_or(root);
        match node {
            MenuNode::Sep => div()
                .my_1()
                .mx_2()
                .h(px(1.0))
                .bg(rgb(t.border_strong))
                .into_any_element(),
            MenuNode::Disabled(text) => div()
                .h(px(MENU_ROW_H))
                .mx_1()
                .px_2()
                .flex()
                .items_center()
                .text_color(rgb(t.text_dim))
                .child(text.clone())
                .into_any_element(),
            MenuNode::Item { label, hint, icon_app, dot, checked, danger, .. } => {
                let mut row = div()
                    .id(("cmrow", idx))
                    .h(px(MENU_ROW_H))
                    .mx_1()
                    .px_2()
                    .rounded_md()
                    .flex()
                    .items_center()
                    .gap_2()
                    .cursor_pointer()
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        if *hovered {
                            match sub {
                                None => this.menu_hover_root(root, cx),
                                Some(j) => this.menu_hover_sub(j, cx),
                            }
                        }
                    }))
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.menu_invoke(root, sub, window, cx);
                    }));
                if selected {
                    row = row.bg(rgb(t.selected));
                }
                if let Some(app) = icon_app {
                    let icon = match lookup_app_icon(app) {
                        Some(handle) => img(ImageSource::Render(handle))
                            .flex_none()
                            .w(px(16.0))
                            .h(px(16.0))
                            .into_any_element(),
                        None => div().flex_none().w(px(16.0)).h(px(16.0)).into_any_element(),
                    };
                    row = row.child(icon);
                }
                if let Some(c) = *dot {
                    row = row.child(div().flex_none().w(px(9.0)).h(px(9.0)).rounded_full().bg(rgb(c)));
                }
                if *checked {
                    row = row.child(div().flex_none().text_color(rgb(t.text_dim)).child("✓"));
                }
                row = row.child(
                    div()
                        .flex_1()
                        .overflow_hidden()
                        .when(sub.is_some(), |d| d.truncate())
                        .when(*danger, |d| d.text_color(rgb(0xff5f57)))
                        .child(label.clone()),
                );
                if let Some(h) = hint {
                    row = row.child(div().flex_none().text_color(rgb(t.text_dim)).child(*h));
                }
                row.into_any_element()
            }
            MenuNode::Sub { label, .. } => div()
                .id(("cmrow", idx))
                .h(px(MENU_ROW_H))
                .mx_1()
                .px_2()
                .rounded_md()
                .flex()
                .items_center()
                .gap_2()
                .cursor_pointer()
                .when(selected, |d| d.bg(rgb(t.selected)))
                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    if *hovered {
                        this.menu_hover_root(root, cx);
                    }
                }))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.menu_hover_root(root, cx);
                }))
                .child(div().flex_1().child(label.clone()))
                .child(div().flex_none().text_color(rgb(t.text_dim)).child("›"))
                .into_any_element(),
        }
    }

    pub(super) fn render_context_menu(&self, viewport: gpui::Size<gpui::Pixels>, cx: &Context<Self>) -> impl IntoElement {
        let menu = self.context_menu.as_ref().expect("called only when open");
        let ms = menu_style();
        let panel = move |rows: Vec<AnyElement>| {
            div()
                .min_w(px(210.0))
                .py_1()
                .bg(ms.bg_rgba())
                .text_color(rgb(ms.text))
                .text_size(px(ms.font_px))
                .rounded_md()
                .border_1()
                .border_color(rgb(theme().border_strong))
                .shadow_lg()
                // Clicks inside the menu shouldn't close it via the backdrop.
                .on_mouse_down(MouseButton::Left, |_, _, cx: &mut App| cx.stop_propagation())
                .children(rows)
        };
        let root_rows: Vec<AnyElement> = menu
            .nodes
            .iter()
            .enumerate()
            .map(|(i, node)| {
                // A submenu parent stays highlighted while its flyout is open.
                let selected = (menu.sel_root == Some(i) && menu.sel_sub.is_none())
                    || menu.open_sub == Some(i);
                self.menu_row(node, selected, i, None, cx)
            })
            .collect();
        // Lay the menu out ourselves (every row height is fixed) so the root
        // panel's position depends only on its own size. It used to share one
        // snapped box with the flyout: near the bottom, opening a tall flyout
        // pushed the whole menu up, the pointer left the parent row, the
        // flyout closed, the menu dropped back… and looped (issue #15).
        let layout = menu_layout(
            (f32::from(viewport.width), f32::from(viewport.height)),
            (menu.x, menu.y),
            &menu.nodes,
            menu.open_sub,
        );
        let (root_x, root_y, flip) = (layout.root_x, layout.root_y, layout.flip);
        let flyout = layout.fly_off.zip(menu.open_sub).and_then(|(off, si)| match menu.nodes.get(si) {
            Some(MenuNode::Sub { items, .. }) => {
                let rows: Vec<AnyElement> = items
                    .iter()
                    .enumerate()
                    .map(|(j, node)| self.menu_row(node, menu.sel_sub == Some(j), si, Some(j), cx))
                    .collect();
                Some((off, si, rows))
            }
            _ => None,
        });

        // Full-window backdrop: any click/right-click outside closes the menu.
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0()
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.close_context_menu(cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| this.close_context_menu(cx)),
            )
            .child(
                // The root panel at its clamped spot; the flyout hangs off its
                // side, positioned relative to it and outside its layout box,
                // so opening it can never move the root.
                div()
                    .absolute()
                    .left(px(root_x))
                    .top(px(root_y))
                    .child(div().relative().child(panel(root_rows)).when_some(flyout, |el, (off, si, rows)| {
                        let fly = div().absolute().top(px(off)).child(
                            panel(rows)
                                .id(("cmflyout", si))
                                .max_w(px(230.0))
                                .max_h((viewport.height - px(16.0)).max(px(0.0)))
                                .overflow_y_scroll()
                                .track_scroll(&menu.flyout_scroll),
                        );
                        el.child(if flip { fly.right_full().mr(px(2.0)) } else { fly.left_full().ml(px(2.0)) })
                    })),
            )
    }

    /// The "Sort By" dropdown (the Finder-style arrange list).
    pub(super) fn render_sort_menu(&self, pane: usize, x: f32, y: f32, cx: &Context<Self>) -> impl IntoElement {
        let t = theme();
        let cur = self.tab(pane).sort_key;
        let asc = self.tab(pane).sort_asc;
        let mut items: Vec<AnyElement> = Vec::new();
        for (i, k) in SortKey::ALL.iter().enumerate() {
            let k = *k;
            let active = k == cur;
            let marker = if active {
                if k == SortKey::None {
                    "•".to_string()
                } else if asc {
                    "▲".to_string()
                } else {
                    "▼".to_string()
                }
            } else {
                " ".to_string()
            };
            items.push(
                div()
                    .id(("sortopt", i))
                    .flex()
                    .items_center()
                    .gap_2()
                    .mx_1()
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .text_color(rgb(t.text))
                    .hover(|s| s.bg(rgb(t.selected)))
                    .child(div().flex_none().w(px(12.0)).text_color(rgb(t.accent)).child(marker))
                    .child(k.label().to_string())
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.sort_menu = None;
                        this.set_sort(pane, k, cx);
                    }))
                    .into_any_element(),
            );
        }

        // Separator + "Group by Kind" toggle (sections in the List view).
        let grouped = prefs().group_by_kind;
        items.push(div().mx_2().my_1().h(px(1.0)).bg(rgb(t.border)).into_any_element());
        items.push(
            div()
                .id("sortopt-group")
                .flex()
                .items_center()
                .gap_2()
                .mx_1()
                .px_3()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .text_color(rgb(t.text))
                .hover(|s| s.bg(rgb(t.selected)))
                .child(
                    div()
                        .flex_none()
                        .w(px(12.0))
                        .text_color(rgb(t.accent))
                        .child(if grouped { "✓" } else { " " }),
                )
                .child(i18n::s().group_by_kind)
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.sort_menu = None;
                    this.toggle_group_by_kind(cx);
                }))
                .into_any_element(),
        );

        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0()
            .occlude()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.sort_menu = None;
                cx.notify();
            }))
            .child(
                anchored()
                    .position(point(px(x), px(y)))
                    .snap_to_window()
                    .child(
                        div()
                            .min_w(px(180.0))
                            .py_1()
                            .bg(rgb(t.surface))
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(t.border_strong))
                            .shadow_lg()
                            .on_mouse_down(MouseButton::Left, |_, _, cx: &mut App| cx.stop_propagation())
                            .children(items),
                    ),
            )
    }

    /// The "Move to Trash" confirmation modal.
    pub(super) fn render_confirm_delete(&self, cx: &Context<Self>) -> impl IntoElement {
        let t = theme();
        let (_, paths) = self.confirm_delete.as_ref().expect("only when open");
        let permanent = self.delete_permanent;
        let msg = if let [path] = paths.as_slice() {
            i18n::fmt_delete_confirm_name(permanent, &path_label(path))
        } else {
            i18n::fmt_delete_confirm_title(permanent, paths.len())
        };

        modal_backdrop(
            cx.listener(|this, _, _, cx| {
                this.confirm_delete = None;
                cx.notify();
            }),
        )
            .child(
                bordered_modal_card(360.0).gap_4()
                    .child(div().text_color(rgb(t.text)).child(msg))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(t.text_muted))
                            .child(if permanent {
                                i18n::s().delete_irreversible
                            } else {
                                i18n::s().delete_recoverable
                            }),
                    )
                    .child(
                        dialog_actions()
                            .child(
                                dialog_cancel_button("del-cancel")
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.confirm_delete = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                dialog_button("del-confirm", if permanent { i18n::s().delete } else { i18n::s().move_to_trash })
                                    .cursor_pointer()
                                    .text_color(rgb(0xffffff))
                                    .bg(rgb(0xd9544f))
                                    .hover(|s| s.bg(rgb(0xc6433e)))
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.perform_delete(cx);
                                    })),
                            ),
                    ),
            )
    }

    /// Whether `path` is the target of the currently-open right-click menu
    /// (so its row can keep the hovered look while the menu is up).
    pub(super) fn is_ctx_target(&self, path: &Path) -> bool {
        self.context_menu
            .as_ref()
            .and_then(|m| m.target.as_ref())
            .is_some_and(|(p, _)| p.as_path() == path)
    }

    /// The compact toolbar's view picker, as a small menu at (x, y).
    pub(super) fn open_view_menu(&mut self, pane: usize, x: f32, y: f32, cx: &mut Context<Self>) {
        self.active_pane = pane;
        let nodes = self.view_nodes(pane);
        self.context_menu = Some(ContextMenu {
            x,
            y,
            target: None,
            nodes,
            open_sub: None,
            flyout_scroll: ScrollHandle::new(),
            sel_root: None,
            sel_sub: None,
        });
        cx.notify();
    }

    fn view_nodes(&self, pane: usize) -> Vec<MenuNode> {
        let cur = self.tab(pane).view;
        [
            (ViewMode::List, i18n::s().as_list),
            (ViewMode::Icons, i18n::s().as_icons),
            (ViewMode::Columns, i18n::s().as_columns),
            (ViewMode::Gallery, i18n::s().as_gallery),
        ]
        .into_iter()
        .map(|(mode, label)| {
            mi_check(label, cur == mode, move |this, _, cx| {
                this.close_context_menu(cx);
                this.set_view(pane, mode, cx);
            })
        })
        .collect()
    }
}
