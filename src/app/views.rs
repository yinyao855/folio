use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use gpui::{
    Animation, AnimationExt, AnyElement, ClickEvent, Context, CursorStyle, div, ease_out_quint,
    ExternalPaths, FontWeight, ImageSource, img, MouseButton, MouseDownEvent, ObjectFit, point, prelude::*,
    px, rgb, rgba, ScrollWheelEvent, SharedString, uniform_list,
};

use crate::i18n;
use crate::fs_listing::folder_size_lookup;
use crate::keymap::char_byte;
use crate::macos::{
    cloud_badged_icon, icon_element, icon_element_sized, ns_view_ptr,
    show_share_picker,
};
use crate::model::{
    Column, GALLERY_STRIP_LEN, ICON_W, path_label, ROW_H, RowRef, SCROLLBAR_FADE, SCROLLBAR_LINGER, SidebarTarget,
    FolderDrag, SortKey, TAB_DRAG_LIVE, TAB_H, TabDrag, TabDragPreview, ViewMode,
};
use crate::prefs::prefs;
use crate::preview::lookup_preview;
use crate::theme::{Theme, theme};
use crate::ui_widgets::{
    breadcrumb_seg, breadcrumb_sep, column_row, dialog_actions, dialog_button,
    entry_opacity, file_row, group_header_row, header_cell, icon_cell, modal_backdrop, modal_card,
    nav_arrow, restrict_scroll_axis,
    static_scrollbar_thumb, tip,
};
use super::Folio;

pub(crate) fn fit_gallery_preview_size(
    img_w: f32, img_h: f32, avail_w: f32, avail_h: f32, max_side: f32,
) -> (f32, f32) {
    if img_w <= 0.0 || img_h <= 0.0 {
        return (0.0, 0.0);
    }
    let (iw, ih) = (f64::from(img_w), f64::from(img_h));
    let scale_w = f64::from(avail_w.min(max_side)) / iw;
    let scale_h = f64::from(avail_h.min(max_side)) / ih;
    let scale = scale_w.min(scale_h).max(0.0);
    ((iw * scale) as f32, (ih * scale) as f32)
}

fn folder_tab_target<E: InteractiveElement>(el: E, pane: usize, index: usize, cx: &Context<Folio>) -> E {
    el.drag_over::<FolderDrag>(|s, _, _, _| s.bg(Theme::alpha(theme().accent, 0x33)))
        .drag_over::<ExternalPaths>(|s, _, _, _| s.bg(Theme::alpha(theme().accent, 0x33)))
        .on_drop(cx.listener(move |this, drag: &FolderDrag, _, cx| {
            this.open_folder_tab_at(pane, index, drag.path.clone(), cx);
        }))
        .on_drop(cx.listener(move |this, drag: &ExternalPaths, _, cx| {
            this.open_external_folders_as_tabs(pane, index, drag.paths(), cx);
        }))
}

impl Folio {
    fn quick_look_icon(&self, pane: usize, path: &Path, icon: AnyElement) -> AnyElement {
        if pane != self.active_pane || self.tab(pane).anchor.as_deref() != Some(path) {
            return icon;
        }
        let source = self.quick_look_source.clone();
        let path = path.to_owned();
        div().relative().flex_none().flex().child(icon)
            .child(gpui::canvas(move |bounds, window, _| {
                let visible = bounds.intersect(&window.content_mask().bounds);
                source.replace((!visible.is_empty()).then(|| (path, visible)));
            }, |_, _, _, _| {}).absolute().inset_0())
            .into_any_element()
    }


    pub(super) fn render_fda_prompt(&self, cx: &Context<Self>) -> impl IntoElement {
        let s = i18n::s();
        let t = theme();
        let later = dialog_button("fda-later", s.fda_later)
            .cursor_pointer()
            .bg(rgb(t.hover))
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.fda_prompt = false;
                cx.notify();
            }));
        let settings = dialog_button("fda-settings", s.fda_settings)
            .cursor_pointer()
            .bg(rgb(t.accent))
            .text_color(rgb(0xffffff))
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                crate::macos::open_full_disk_access_settings(cx);
                this.fda_prompt = false;
                cx.notify();
            }));

        modal_backdrop(cx.listener(|this, _, _, cx| {
            this.fda_prompt = false;
            cx.notify();
        }))
        .child(
            modal_card(440.0)
                .max_w_full()
                .text_color(rgb(t.text))
                .child(div().font_weight(FontWeight::SEMIBOLD).child(s.fda_title))
                .child(div().text_color(rgb(t.text_muted)).child(s.fda_body))
                .child(dialog_actions().child(later).child(settings)),
        )
    }

    /// A floating, draggable scrollbar thumb sized/positioned from the list's
    /// scroll state. Returns `None` when the content fits (or isn't measured yet).
    fn scrollbar_thumb(&self, pane: usize, cx: &Context<Self>) -> Option<AnyElement> {
        let state = self.tab(pane).scroll_handle.0.borrow();
        let base = &state.base_handle;
        let viewport = f64::from(base.bounds().size.height) as f32;
        let max = f64::from(base.max_offset().height) as f32;
        if viewport <= 1.0 || max <= 1.0 {
            return None;
        }
        let scrolled = (-(f64::from(base.offset().y) as f32)).clamp(0.0, max);
        let content = viewport + max;
        let min_thumb = 28.0_f32;
        let thumb_h = (viewport * viewport / content).clamp(min_thumb, viewport);
        let thumb_top = (viewport - thumb_h) * (scrolled / max);

        // macOS-style overlay bar: solid while scrolling or dragging, fades out
        // shortly after the last scroll, and disappears entirely once faded.
        let dragging = self.scroll_drag.is_some_and(|d| d.pane == pane);
        let tab = self.tab(pane);
        let idle = tab.last_scroll.elapsed().as_secs_f32();
        if !dragging && idle > SCROLLBAR_LINGER + SCROLLBAR_FADE {
            return None;
        }
        // Derive the thumb from the theme's text color so it stays visible on
        // light themes (a hardcoded white thumb vanished on light backgrounds).
        let color = if dragging {
            Theme::alpha(theme().text, 0x66)
        } else {
            Theme::alpha(theme().text, 0x33)
        };

        let thumb = div()
            .id(("scrollbar-thumb", pane))
            .absolute()
            .top(px(thumb_top))
            .right(px(2.0))
            .w(px(8.0))
            .h(px(thumb_h))
            .rounded_full()
            .bg(color)
            .cursor(CursorStyle::PointingHand)
            .hover(|s| s.bg(Theme::alpha(theme().text, 0x55)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                    this.begin_scroll_drag(pane, f32::from(ev.position.y));
                    cx.notify();
                }),
            );

        if dragging || idle < SCROLLBAR_LINGER {
            Some(thumb.into_any_element())
        } else {
            // Idle: ease the thumb's opacity out. The epoch keys the animation
            // so each scroll burst restarts the fade from opaque.
            Some(
                thumb
                    .with_animation(
                        SharedString::from(format!("sb-fade-{pane}-{}", tab.scroll_epoch)),
                        Animation::new(Duration::from_millis((SCROLLBAR_FADE * 1000.0) as u64))
                            .with_easing(ease_out_quint()),
                        move |el, t| el.opacity(1.0 - t),
                    )
                    .into_any_element(),
            )
        }
    }

    /// The top bar for a pane: back/forward arrows then either the clickable
    /// breadcrumb or, in edit mode, an editable text field.
    fn render_path_bar(&self, pane: usize, cx: &Context<Self>) -> impl IntoElement {
        let tab = self.tab(pane);
        let can_back = tab.hist_pos > 0;
        let can_fwd = tab.hist_pos + 1 < tab.history.len();

        let content: AnyElement = if tab.editing_path.is_some() {
            self.render_path_editor(pane).into_any_element()
        } else {
            self.render_breadcrumb(pane, cx).into_any_element()
        };

        div()
            .flex_none()
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .py_1()
            .min_w_0()
            .overflow_hidden()
            .border_b_1()
            .border_color(rgb(theme().border))
            // Right-click the nav bar → New Tab / Copy Path / Reveal in Finder.
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                    let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
                    this.open_sidebar_menu(x, y, SidebarTarget::NavBar(pane), cx);
                    cx.stop_propagation();
                }),
            )
            .child(nav_arrow(
                ("nav-back", pane),
                "‹",
                i18n::s().back,
                can_back,
                cx.listener(move |this, _, _, cx| this.go_back(pane, cx)),
            ))
            .child(nav_arrow(
                ("nav-fwd", pane),
                "›",
                i18n::s().forward,
                can_fwd,
                cx.listener(move |this, _, _, cx| this.go_forward(pane, cx)),
            ))
            .child(content)
            .child(self.render_view_toolbar(pane, cx))
    }

    /// View-mode switcher (list / icons / gallery) + the Sort-By button.
    fn render_view_toolbar(&self, pane: usize, cx: &Context<Self>) -> impl IntoElement {
        let t = theme();
        let view = self.tab(pane).view;
        let btn = |id: &'static str, glyph: &'static str, name: &'static str, mode: ViewMode, cx: &Context<Self>| {
            let on = view == mode;
            div()
                .id((id, pane)) // ids must be unique per pane, or only one pane works
                .flex_none()
                .w(px(24.0))
                .h(px(22.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .cursor_pointer()
                .text_color(if on { rgb(t.text) } else { rgb(t.text_dim) })
                .when(on, |s| s.bg(rgb(t.surface)))
                .hover(|s| s.bg(rgb(t.hover)))
                .child(glyph)
                .tooltip(tip(name))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.set_view(pane, mode, cx);
                }))
        };
        // Magnifier that opens the command palette (Cmd+P) — a mouse-reachable
        // entry point sitting alongside the view-mode icons.
        let search_btn = div()
            .id(("palette-search", pane))
            .flex_none()
            .w(px(24.0))
            .h(px(22.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded_md()
            .cursor_pointer()
            .text_color(rgb(t.text_dim))
            .hover(|s| s.bg(rgb(t.hover)).text_color(rgb(t.text)))
            .child("🔍")
            .tooltip(tip(i18n::s().search_tooltip))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.active_pane = pane;
                if !this.palette_open {
                    this.toggle_palette(window, cx);
                }
            }));
        // New Folder — creates a folder in this pane and drops into rename.
        // Remote tabs can't create folders locally, so hide it there.
        let is_remote = self.tab(pane).remote.is_some();
        let new_folder_btn = div()
            .id(("tb-new-folder", pane))
            .flex_none()
            .w(px(24.0))
            .h(px(22.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded_md()
            .cursor_pointer()
            .text_color(rgb(t.text_dim))
            .hover(|s| s.bg(rgb(t.hover)).text_color(rgb(t.text)))
            .child("🗀")
            .tooltip(tip(i18n::s().new_folder_tooltip))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.active_pane = pane;
                this.new_folder(pane, window, cx);
            }));
        // Delete — Trash the selection; greyed out when nothing is selected.
        let has_sel =
            !self.tab(pane).selection.is_empty() || self.tab(pane).anchor.is_some();
        let delete_btn = div()
            .id(("tb-delete", pane))
            .flex_none()
            .w(px(24.0))
            .h(px(22.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded_md()
            .when(has_sel, |d| d.text_color(rgb(t.text_dim)))
            .when(!has_sel, |d| d.text_color(Theme::alpha(t.text_dim, 0x66)))
            .child("🗑")
            .tooltip(tip(if has_sel { i18n::s().trash_tooltip } else { i18n::s().trash_select_tooltip }))
            .when(has_sel, |d| {
                d.cursor_pointer()
                    .hover(|s| s.bg(rgb(t.hover)).text_color(rgb(t.text)))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.active_pane = pane;
                        this.request_delete(pane, cx);
                    }))
            });
        // Sort has no effect in Column view (columns are always folders-first,
        // by name), so grey it out and make it inert there rather than misleading.
        let sort_enabled = view != ViewMode::Columns;
        let sort_btn = div()
            .id(("sort-by", pane))
            .flex_none()
            .px_2()
            .h(px(22.0))
            .flex()
            .items_center()
            .rounded_md()
            .when(sort_enabled, |d| d.text_color(rgb(t.text_dim)))
            .when(!sort_enabled, |d| d.text_color(Theme::alpha(t.text_dim, 0x66)))
            .child("⇅")
            .tooltip(tip(if sort_enabled { i18n::s().sort_by } else { i18n::s().sort_column_tooltip }))
            .when(sort_enabled, |d| {
                d.cursor_pointer()
                    .hover(|s| s.bg(rgb(t.hover)).text_color(rgb(t.text)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                            let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
                            this.sort_menu = Some((pane, x, y));
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    )
            });
        // Share the selection (the native share popover, at the button).
        let share_btn = div()
            .id(("tb-share", pane))
            .flex_none()
            .w(px(24.0))
            .h(px(22.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded_md()
            .when(has_sel, |d| d.text_color(rgb(t.text_dim)))
            .when(!has_sel, |d| d.text_color(Theme::alpha(t.text_dim, 0x66)))
            .child("⇪")
            .tooltip(tip(if has_sel { i18n::s().share_tooltip } else { i18n::s().share_select_tooltip }))
            .when(has_sel, |d| {
                d.cursor_pointer()
                    .hover(|s| s.bg(rgb(t.hover)).text_color(rgb(t.text)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                            this.active_pane = pane;
                            let targets = this.action_targets(pane);
                            if let Some(view) = ns_view_ptr(window) {
                                let at = (f32::from(ev.position.x), f32::from(ev.position.y));
                                show_share_picker(view, at, &targets);
                            }
                            cx.stop_propagation();
                        }),
                    )
            });
        // A narrow pane (split view) can't fit every button beside a useful
        // breadcrumb: the four view buttons fold into one that opens a view
        // menu, and in a very narrow pane the extras step aside too.
        let w = self.pane_widths[pane].get();
        let compact = w > 0.0 && w < 640.0;
        let tiny = w > 0.0 && w < 470.0;
        let (cur_glyph, cur_name) = match view {
            ViewMode::List => ("☰", i18n::s().list),
            ViewMode::Icons => ("▦", i18n::s().icons),
            ViewMode::Columns => ("▥", i18n::s().columns),
            ViewMode::Gallery => ("▭", i18n::s().gallery),
        };
        let view_menu_btn = div()
            .id(("view-menu", pane))
            .flex_none()
            .px_1p5()
            .h(px(22.0))
            .flex()
            .items_center()
            .gap_0p5()
            .rounded_md()
            .cursor_pointer()
            .text_color(rgb(t.text))
            .bg(rgb(t.surface))
            .hover(|s| s.bg(rgb(t.hover)))
            .child(cur_glyph)
            .child(div().text_xs().text_color(rgb(t.text_dim)).child("▾"))
            .tooltip(tip(i18n::fmt_view_tooltip(cur_name)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                    let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
                    this.open_view_menu(pane, x, y, cx);
                    cx.stop_propagation();
                }),
            );
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap_1()
            .pl_2()
            // File actions (hidden on remote tabs, which can't create locally).
            .when(!is_remote && !tiny, |d| d.child(new_folder_btn))
            .when(!is_remote, |d| d.child(share_btn).child(delete_btn))
            .when(!tiny, |d| d.child(search_btn))
            .when(compact, |d| d.child(view_menu_btn))
            .when(!compact, |d| {
                d.child(btn("view-list", "☰", i18n::s().list_view, ViewMode::List, cx))
                    .child(btn("view-icons", "▦", i18n::s().icon_view, ViewMode::Icons, cx))
                    .child(btn("view-columns", "▥", i18n::s().column_view, ViewMode::Columns, cx))
                    .child(btn("view-gallery", "▭", i18n::s().gallery_view, ViewMode::Gallery, cx))
            })
            .child(sort_btn)
    }

    /// Clickable breadcrumb for a pane. Segments up to and including the current
    /// directory are bright; any deeper "forward tail" is grayed but still
    /// clickable. Empty space to the right enters edit mode.
    fn render_breadcrumb(&self, pane: usize, cx: &Context<Self>) -> impl IntoElement {
        use std::path::Component;

        let tab = self.tab(pane);
        let current_dir = tab.current_dir.clone();
        // Show the deepest tail if the current dir is an ancestor of it.
        let display = match &tab.deepest {
            Some(d) if d.starts_with(&current_dir) => d.clone(),
            _ => current_dir.clone(),
        };

        // A remote tab's root is the server, not the local disk.
        let root_label = match &tab.remote {
            Some(s) => s.name.clone(),
            None => "Macintosh HD".to_string(),
        };
        let mut segs: Vec<AnyElement> = Vec::new();
        let mut current_child = None;
        if tab.is_finder_recents() {
            current_child = Some(0);
            segs.push(breadcrumb_seg(pane * 4096, pane, path_label(&current_dir), current_dir.clone(), true, true, cx));
        } else {
            let mut acc = PathBuf::new();
            let mut idx = 0usize;
            for comp in display.components() {
                let (label, full) = match comp {
                    Component::RootDir => {
                        acc.push("/");
                        (root_label.clone(), acc.clone())
                    }
                    Component::Normal(s) => {
                        acc.push(s);
                        (s.to_string_lossy().into_owned(), acc.clone())
                    }
                    _ => continue,
                };
                if idx > 0 {
                    segs.push(breadcrumb_sep());
                }
                let active = current_dir.starts_with(&full);
                // Palette-on-click only for the crumb of the CURRENT dir, and only
                // on local tabs (Reveal in Finder etc. make no sense for a remote
                // path — there the crumb keeps its refresh/navigate behavior).
                let is_current = full == current_dir && tab.remote.is_none();
                if full == current_dir {
                    current_child = Some(segs.len());
                }
                segs.push(breadcrumb_seg(pane * 4096 + idx, pane, label, full, active, is_current, cx));
                idx += 1;
            }
        }

        // A long path scrolls sideways (trackpad, or the mouse wheel — which
        // gpui maps onto x for an x-only scroller). On navigation it jumps to
        // keep the current folder's crumb in view.
        let key = (display.clone(), current_dir.clone());
        if tab.crumb_pinned.borrow().as_ref() != Some(&key) {
            if let Some(ix) = current_child {
                tab.crumb_scroll.scroll_to_item(ix);
            }
            *tab.crumb_pinned.borrow_mut() = Some(key);
        }
        div()
            .id(("breadcrumb", pane))
            .flex()
            .items_center()
            .flex_1()
            .min_w_0()
            // Scroll (and clip) so long paths can't paint over the toolbar or
            // bleed into the neighbouring pane when a pane is narrow.
            .overflow_x_scroll()
            .track_scroll(&tab.crumb_scroll)
            .h(px(22.0))
            .children(segs)
            // Filler captures clicks on the empty part of the bar → edit mode.
            .child(
                div()
                    .id(("path-edit-zone", pane))
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .cursor_text()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.begin_path_edit(pane, window, cx)
                    })),
            )
    }

    /// The editable address-bar field shown in edit mode.
    fn render_path_editor(&self, pane: usize) -> impl IntoElement {
        let t = theme();
        let tab = self.tab(pane);
        let text = tab.editing_path.clone().unwrap_or_default();

        // The editable text: either a highlighted selection span, or the text
        // split around a static caret at the cursor.
        let field = if let Some((lo, hi)) = self.path_sel(pane) {
            let (bl, bh) = (char_byte(&text, lo), char_byte(&text, hi));
            div()
                .flex()
                .items_center()
                .child(div().flex_none().child(text[..bl].to_string()))
                .child(
                    div()
                        .flex_none()
                        .bg(Theme::alpha(t.accent, 0x66))
                        .rounded_sm()
                        .child(text[bl..bh].to_string()),
                )
                .child(div().flex_none().child(text[bh..].to_string()))
        } else {
            let cursor = tab.path_cursor.min(text.chars().count());
            let b = char_byte(&text, cursor);
            div()
                .flex()
                .items_center()
                .child(div().flex_none().child(text[..b].to_string()))
                // Blinking would need a timer; a static caret reads clearly.
                .child(div().flex_none().w(px(1.5)).h(px(14.0)).bg(rgb(t.text)))
                .child(div().flex_none().child(text[b..].to_string()))
        };

        // A long path scrolls inside the field (clipped, never spilling over
        // the toolbar or the next pane), kept scrolled so the caret / selection
        // — child 1 of the text row — stays in view while editing.
        tab.path_scroll.scroll_to_item(1);
        let field = field
            .id(("path-field", pane))
            .flex_1()
            .min_w_0()
            .overflow_x_scroll()
            .track_scroll(&tab.path_scroll);

        div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .items_center()
            .px_2()
            .h(px(22.0))
            .rounded_md()
            .bg(rgb(t.surface))
            .border_1()
            .border_color(rgb(t.accent))
            .text_color(rgb(t.text))
            .child(field)
    }

    /// The tab strip atop a pane: draggable tab chips + a "+" button.
    fn render_tab_strip(&self, pane: usize, cx: &Context<Self>) -> impl IntoElement {
        let t = theme();
        let p = self.pane(pane);
        let mut chips: Vec<AnyElement> = Vec::new();
        for (i, tab) in p.tabs.iter().enumerate() {
            let active = i == p.active && pane == self.active_pane;
            let label = if tab.settings { i18n::s().settings_with_icon.to_owned() } else { tab.display_label() };
            let drag_label = label.clone();
            let drag = TabDrag { window: self.window.window_id(), pane, tab: i };
            chips.push(
                div()
                    .id(("tab", pane * 4096 + i))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .h(px(TAB_H - 6.0))
                    .max_w(px(180.0))
                    .rounded_md()
                    .cursor_pointer()
                    .text_color(if active { rgb(t.text) } else { rgb(t.text_muted) })
                    .bg(if active { rgb(t.surface) } else { rgba(0x00000000) })
                    .hover(|s| s.bg(rgb(t.hover)))
                    .active(|s| s.bg(rgb(t.selected)))
                    // Drag this tab (live floating preview).
                    .map(|el| folder_tab_target(el, pane, i, cx))
                    .on_drag(drag, move |_, _, _, cx| {
                        TAB_DRAG_LIVE.store(true, Ordering::Relaxed);
                        cx.new(|_| TabDragPreview {
                            label: drag_label.clone(),
                        })
                    })
                    // Drop another tab here → insert at this position.
                    .drag_over::<TabDrag>(|s, _, _, _| s.bg(Theme::alpha(theme().accent, 0x33)))
                    .on_drop(cx.listener(move |this, from: &TabDrag, _, cx| {
                        this.move_tab(*from, pane, i, cx);
                    }))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.select_tab(pane, i, cx);
                    }))
                    // Right-click → tab context menu (New/Duplicate/Close/…).
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                            let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
                            this.open_sidebar_menu(x, y, SidebarTarget::Tab(pane, i), cx);
                            cx.stop_propagation();
                        }),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(label.clone()),
                    )
                    .child(
                        div()
                            .id(("tab-close", pane * 4096 + i))
                            .flex_none()
                            .px_1()
                            .rounded_sm()
                            .text_color(rgb(t.text_dim))
                            .hover(|s| s.text_color(rgb(t.text)).bg(rgb(t.selected)))
                            .child("×")
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.close_tab(pane, i, cx);
                                cx.stop_propagation();
                            })),
                    )
                    .into_any_element(),
            );
        }

        div()
            .flex_none()
            .flex()
            .items_center()
            .gap_1()
            .px_1()
            .h(px(TAB_H))
            .bg(rgb(t.sidebar))
            .border_b_1()
            .border_color(rgb(t.border))
            // Dropping on empty strip space appends to this pane.
            .map(|el| folder_tab_target(el, pane, usize::MAX, cx))
            .drag_over::<TabDrag>(|s, _, _, _| s.bg(rgb(theme().hover)))
            .on_drop(cx.listener(move |this, from: &TabDrag, _, cx| {
                let len = this.pane(pane).tabs.len();
                this.move_tab(*from, pane, len, cx);
            }))
            .children(chips)
            .child(
                div()
                    .id(("tab-add", pane))
                    .flex_none()
                    .w(px(22.0))
                    .h(px(22.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_md()
                    .cursor_pointer()
                    .text_color(rgb(t.text_muted))
                    .hover(|s| s.bg(rgb(t.hover)).text_color(rgb(t.text)))
                    .active(|s| s.bg(rgb(t.selected)))
                    .child("+")
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.new_tab_in(pane, cx);
                    })),
            )
    }

    /// Render one pane: tab strip → path bar → column header → virtualized
    /// listing + scrollbar, plus the right-edge split drop zone.
    pub(super) fn render_pane(&mut self, pane: usize, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.pane_has_tabs(pane) {
            let t = theme();
            let s = i18n::s();
            let canvas = div().flex_1().min_h_0().flex().flex_col().gap_2()
                .items_center().justify_center()
                .child(div().text_lg().child(s.no_open_tabs))
                .child(div().text_center().text_color(rgb(t.text_muted)).child(s.no_open_tabs_hint))
                .child(div().id("empty-new-tab").mt_2().px_3().py_1().rounded_md()
                    .cursor_pointer().bg(rgb(t.selected)).hover(|s| s.bg(rgb(t.hover)))
                    .child(s.new_tab_button)
                    .on_click(cx.listener(move |this, _, _, cx| this.new_tab_in(pane, cx))));
            return div().size_full().flex().flex_col().child(self.render_tab_strip(pane, cx))
                .child(folder_tab_target(canvas, pane, 0, cx)).into_any_element();
        }
        // A Settings tab: just the tab strip over the embedded Settings view.
        if let (true, Some(sv)) = (self.tab(pane).settings, self.settings_view.clone()) {
            let active = pane == self.active_pane && self.panes.len() > 1;
            return div()
                .flex()
                .flex_col()
                .min_w_0()
                .h_full()
                .when(self.panes.len() > 1, |s| {
                    s.border_t_2().border_color(if active { rgb(theme().accent) } else { rgba(0x00000000) })
                })
                .capture_any_mouse_down(cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                    if this.active_pane != pane {
                        this.active_pane = pane;
                        cx.notify();
                    }
                }))
                .child(self.render_tab_strip(pane, cx))
                .child(div().flex_1().min_h_0().child(sv))
                .into_any_element();
        }
        let tab = self.tab(pane);
        let view = tab.view;
        let empty_folder = tab.listed.as_ref() == Some(&tab.current_dir) && !tab.loading && tab.entries.is_empty() && tab.find_query.is_none();
        // Highlight the active pane's border (only meaningful when split).
        let split = self.panes.len() > 1;
        let active = pane == self.active_pane;
        let pane_width = self.pane_widths[pane].clone();
        let body: AnyElement = match view {
            ViewMode::List => self.render_list_body(pane, cx),
            ViewMode::Icons => self.render_icons_body(pane, cx),
            ViewMode::Columns => self.render_columns_body(pane, cx),
            ViewMode::Gallery => self.render_gallery_body(pane, cx),
        };

        div()
            .relative()
            .flex()
            .flex_col()
            .min_w_0()
            .h_full()
            // Measure the pane each frame (the toolbar compacts when narrow).
            .child(
                gpui::canvas(
                    move |bounds, _, _| {
                        pane_width.set(bounds.size.width.into())
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            // When split, a thin accent rule marks the pane that keystrokes
            // go to (the other pane's rule is transparent so nothing shifts).
            .when(split, |s| {
                s.border_t_2().border_color(if active {
                    rgb(theme().accent)
                } else {
                    rgba(0x00000000)
                })
            })
            // Activate the clicked pane in the capture phase so rows, headers,
            // buttons and scrollbars that stop propagation can't swallow the press.
            // Keyboard actions like ⇧⌘G then target the pane you clicked.
            .capture_any_mouse_down(cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                if this.active_pane != pane {
                    this.active_pane = pane;
                    cx.notify();
                }
            }))
            .child(self.render_tab_strip(pane, cx))
            // Path bar: back/forward arrows + breadcrumb + view/sort toolbar.
            .child(self.render_path_bar(pane, cx))
            // Body plus the always-present bottom-right filter affordance,
            // overlaid in a shared relative container so it covers every view.
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(body)
                    .when(empty_folder && matches!(view, ViewMode::List | ViewMode::Icons), |d| {
                        d.child(
                            div()
                                .absolute()
                                .top(px(64.0))
                                .left_0()
                                .right_0()
                                .flex()
                                .justify_center()
                                .text_xs()
                                .text_color(rgb(theme().text_dim))
                                .child(i18n::s().empty_folder),
                        )
                    })
                    .children(self.rename_error_pill(pane))
                    .child(self.render_filter_box(pane, cx)),
            )
            .into_any_element()
    }

    /// The List view body: clickable column header + virtualized rows.
    fn render_list_body(&self, pane: usize, cx: &Context<Self>) -> AnyElement {
        let tab = self.tab(pane);
        // In find mode the list shows the filtered results (no ".." row);
        // otherwise the full directory with a leading ".." when there's a parent.
        let find_active = tab.find_query.is_some();
        let has_parent = !find_active && prefs().show_parent && tab.parent_dir().is_some();
        let item_count = if find_active {
            tab.find_results.len()
        } else {
            tab.rows_len() + usize::from(has_parent)
        };
        let scroll = tab.scroll_handle.clone();
        let h_scroll = tab.h_scroll.clone();
        let pane_dir = tab.current_dir.clone();
        let fw = self.fitted_widths(pane);
        let total_w = fw.name + fw.kind + fw.date + fw.size + 24.0;
        // Only engage horizontal scrolling when the columns genuinely overflow
        // the pane — otherwise the small x component of a trackpad flick
        // jiggles the listing sideways while scrolling vertically.
        let h_vw = f64::from(h_scroll.bounds().size.width) as f32;
        let h_overflows = h_vw > 1.0 && total_w > h_vw + 1.0;
        let h_max = (total_w - h_vw).max(0.0);
        let hx = f64::from(h_scroll.offset().x) as f32;
        if hx < -h_max || hx > 0.0 {
            let y = h_scroll.offset().y;
            h_scroll.set_offset(point(px(hx.clamp(-h_max, 0.0)), y));
        }

                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    // Dropping file(s) on empty pane space moves them here. The
                    // tint comes from our tracked drop target rather than
                    // gpui's per-element drag hover, so it can't flicker
                    // between the source and destination panes.
                    .when(
                        cx.has_active_drag() && self.drop_hover == Some((pane, None)),
                        |s| s.bg(Theme::alpha(theme().accent, 0x22)),
                    )
                    .on_drop(cx.listener(move |this, drag: &ExternalPaths, _, cx| {
                        this.drop_files(pane, pane_dir.clone(), drag.paths().to_vec(), cx);
                    }))
                    .child(
                        // Horizontal scroller holding the column header + rows, so
                        // they scroll sideways together and never overflow the pane.
                        div()
                            .id(("hscroll", pane))
                            .size_full()
                            // Horizontal scrolling is driven by hand, not by
                            // overflow_x_scroll: gpui turns a plain vertical
                            // wheel into a sideways scroll on an x-only
                            // scroller, and trackpad drift nudged it too
                            // (issue #13). Only a mostly-horizontal gesture
                            // (or Shift+wheel) moves the columns sideways; the
                            // offset still lives in `h_scroll` via track_scroll.
                            .overflow_hidden()
                            .track_scroll(&h_scroll)
                            .when(h_overflows, |d| {
                                d.on_scroll_wheel(cx.listener(move |this, ev: &ScrollWheelEvent, window, cx| {
                                    let delta = ev.delta.pixel_delta(window.line_height());
                                    let (dx, dy) = (f32::from(delta.x), f32::from(delta.y));
                                    let sideways = if ev.modifiers.shift && dx == 0.0 {
                                        dy
                                    } else if dx.abs() > dy.abs() * 1.5 {
                                        dx
                                    } else {
                                        return;
                                    };
                                    let h = this.tab(pane).h_scroll.clone();
                                    let vw = f64::from(h.bounds().size.width) as f32;
                                    let max = (total_w - vw).max(0.0);
                                    let cur = f64::from(h.offset().x) as f32;
                                    let y = h.offset().y;
                                    h.set_offset(point(px((cur + sideways).clamp(-max, 0.0)), y));
                                    cx.notify();
                                }))
                            })
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .h_full()
                                    .w_full()
                                    .min_w(px(total_w))
                                    .child(self.column_header(pane, cx))
                                    .child(
                                        div()
                                            .relative()
                                            .flex_1()
                                            .min_h_0()
                                            // Right-click empty space → New menu.
                                            .on_mouse_down(
                                                MouseButton::Right,
                                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                                    let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
                                                    this.open_context_menu(pane, x, y, None, cx);
                                                }),
                                            )
                                            // Press on blank space, or on a row's
                                            // Kind/Date/Size area (only the name
                                            // cell stops propagation), → start a
                                            // marquee. Skip modified presses so
                                            // Cmd/Shift-click keep their toggle /
                                            // range-extend meaning (a marquee
                                            // start would clear the selection).
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                                    if ev.modifiers.platform || ev.modifiers.shift {
                                                        return;
                                                    }
                                                    // A press on a row's NAME cell armed a
                                                    // file drag (runs first, it's deeper);
                                                    // that gesture is a click-or-drag, never
                                                    // a marquee. drag_candidate is cleared on
                                                    // every mouse-up, so this can't go stale.
                                                    if this.drag_candidate.is_some() {
                                                        return;
                                                    }
                                                    this.begin_marquee(
                                                        pane,
                                                        f32::from(ev.position.x),
                                                        f32::from(ev.position.y),
                                                        cx,
                                                    );
                                                }),
                                            )
                                            .children(self.marquee_rect(pane))
                                            .child(uniform_list(
                    ("file-list", pane),
                    item_count,
                    cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                        let Some(tab) = this.tab_opt(pane) else { return Vec::new() };
                        let widths = this.fitted_widths(pane);
                        let find_active = tab.find_query.is_some();
                        let has_parent = !find_active && prefs().show_parent && tab.parent_dir().is_some();
                        let base_dir = tab.current_dir.clone();
                        let mut items: Vec<AnyElement> = Vec::with_capacity(range.len());

                        for ix in range {
                            let row_key = pane * 100_000 + ix;
                            if has_parent && ix == 0 {
                                let parent = tab.parent_dir().expect("parent row");
                                let icon = icon_element(&parent, true);
                                items.push(
                                    file_row(
                                        "..",
                                        true,
                                        0,
                                        None,        // no size for the ".." row
                                        None,
                                        true,        // ".." has no metadata to load
                                        row_key,
                                        false,
                                        false,       // ".." is never the menu target
                                        false,       // ".." is never cut
                                        widths,
                                        icon,
                                        true,        // accepts drops (move into parent)
                                        this.drop_hover == Some((pane, Some(ix))),
                                        None,        // never renamed
                                        cx.listener({
                                            let parent = parent.clone();
                                            move |this, _: &ClickEvent, _, cx| {
                                                // Finishing a marquee over ".." must
                                                // not navigate away.
                                                if this.marquee_click_suppressed() {
                                                    return;
                                                }
                                                this.navigate_in(pane, parent.clone(), cx);
                                            }
                                        }),
                                        // ".." → background (New Folder/File) menu.
                                        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                            let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
                                            this.open_context_menu(pane, x, y, None, cx);
                                            cx.stop_propagation();
                                        }),
                                        cx.listener(move |this, drag: &ExternalPaths, _, cx| {
                                            this.drop_files(pane, parent.clone(), drag.paths().to_vec(), cx);
                                        }),
                                        // ".." isn't draggable — no drag candidate. Let the
                                        // press bubble so the row's click (navigate up)
                                        // registers; swallowing it here dead-ends clicks
                                        // on the ".." name. A marquee starting from this
                                        // press is fine: a stationary release still
                                        // navigates (zero displacement isn't suppressed).
                                        |_: &MouseDownEvent, _, _| {},
                                        // ".." can't be renamed; no hover tracking.
                                        |_: &bool, _, _| {},
                                    )
                                    .into_any_element(),
                                );
                                continue;
                            }

                            let tab = this.tab(pane);
                            let entry_ix = if find_active {
                                tab.find_results[ix]
                            } else {
                                let row = ix - usize::from(has_parent);
                                match tab.row_ref(row) {
                                    Some(RowRef::Entry(e)) => e,
                                    Some(RowRef::Spacer) => {
                                        items.push(div().flex_none().w_full().h(px(ROW_H)).into_any_element());
                                        continue;
                                    }
                                    Some(RowRef::Header(k)) => {
                                        let (_, label, count) = &tab.group_marks[k];
                                        items.push(group_header_row(i18n::kind_category_display(label), *count, widths).into_any_element());
                                        continue;
                                    }
                                    None => continue,
                                }
                            };
                            let entry = &tab.entries[entry_ix];
                            let name = entry.name.clone();
                            let is_dir = entry.is_dir;
                            let entry_size = entry.size;
                            let modified = entry.modified;
                            let entry_loaded = entry.loaded;
                            let target = entry.path(&base_dir);
                            let cloud = this.cloud_state(&target, is_dir);
                            // Folder sizes: look up the cached total, kicking off
                            // a background sum on first sight (List view only).
                            let folder_size = if is_dir && tab.remote.is_none() {
                                let fs = folder_size_lookup(&target);
                                if fs.is_none() {
                                    this.ensure_folder_size(target.clone(), cx);
                                }
                                fs
                            } else {
                                None
                            };
                            let ctx_target = target.clone();
                            let drop_target = target.clone();
                            let hover_target = target.clone();
                            let is_selected = tab.selection.contains(&target);
                            let ctx_active = this.is_ctx_target(&target);
                            let rename_text = this
                                .rename
                                .as_ref()
                                .filter(|r| r.path == target)
                                .map(|r| (r.text.clone(), r.cursor, r.anchor, this.rename_error().is_some()));
                            // Don't drag the row while it's being renamed.
                            let drag_target = if rename_text.is_some() {
                                None
                            } else {
                                Some(target.clone())
                            };
                            let icon = cloud_badged_icon(icon_element(&target, is_dir), cloud, 11.0);
                            let icon = this.quick_look_icon(pane, &target, icon);

                            items.push(
                                file_row(
                                    &name,
                                    is_dir,
                                    entry_size,
                                    folder_size,
                                    modified,
                                    entry_loaded,
                                    row_key,
                                    is_selected,
                                    ctx_active,
                                    this.is_cut_path(&target),
                                    widths,
                                    icon,
                                    is_dir,            // folders accept drops
                                    this.drop_hover == Some((pane, Some(ix))),
                                    rename_text,       // editable name when renaming
                                    cx.listener(move |this, ev: &ClickEvent, _, cx| {
                                        // Cmd/Shift extend the selection; otherwise
                                        // folders open and files select / double-open.
                                        this.click_entry(pane, target.clone(), is_dir, ev, cx);
                                    }),
                                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                        let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
                                        this.open_context_menu(
                                            pane,
                                            x,
                                            y,
                                            Some((ctx_target.clone(), is_dir)),
                                            cx,
                                        );
                                        cx.stop_propagation();
                                    }),
                                    cx.listener(move |this, drag: &ExternalPaths, _, cx| {
                                        // Drop onto a folder → move (or upload) the file(s) into it.
                                        this.drop_files(pane, drop_target.clone(), drag.paths().to_vec(), cx);
                                    }),
                                    cx.listener(move |this, ev: &MouseDownEvent, _, _cx| {
                                        // Arm a file drag, but DON'T stop propagation:
                                        // the row's own click handler is an ANCESTOR of
                                        // the name cell this press lands on, and gpui
                                        // only registers a click if the row sees the
                                        // mouse-down too (swallowing it here made name
                                        // clicks select nothing). The marquee container
                                        // skips presses that armed a drag instead.
                                        if let Some(dp) = &drag_target {
                                            let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
                                            this.drag_candidate = Some((pane, dp.clone(), (x, y)));
                                        }
                                    }),
                                    cx.listener(move |this, on: &bool, _, cx| {
                                        this.hover_entry(pane, &hover_target, *on, cx);
                                    }),
                                )
                                .into_any_element(),
                            );
                        }
                        items
                    }),
                )
                .size_full()
                .track_scroll(scroll)
                .on_scroll_wheel(cx.listener(move |this, _: &ScrollWheelEvent, _, cx| {
                    this.active_pane = pane;
                    this.mark_scrolled(pane, cx);
                    cx.notify()
                }))
                // Vertical only: gpui would otherwise feed a purely sideways
                // swipe into the vertical scroll.
                .map(restrict_scroll_axis),
                                            ) // close listing div .child(uniform_list)
                                    ) // close content flex_col .child(listing div)
                            ) // close hscroll .child(content)
                    ) // close body .child(hscroll)
                    // Vertical scrollbar, pinned to the pane's right edge.
                    .children(self.scrollbar_thumb(pane, cx))
                    // Horizontal scrollbar, shown when columns overflow.
                    .children(self.h_scrollbar_thumb(pane, total_w, cx))
                    // (The filter box is rendered once at the pane level.)
                    .into_any_element()
    }

    /// The Icons view body: a virtualized grid of large icons.
    fn render_icons_body(&self, pane: usize, cx: &Context<Self>) -> AnyElement {
        let tab = self.tab(pane);
        let scroll = tab.scroll_handle.clone();
        let pane_dir = tab.current_dir.clone();
        let width = self.pane_list_width(pane).max(240.0);
        let cell_w = 108.0_f32;
        let cols = ((width / cell_w).floor() as usize).max(1);
        let n = if tab.find_query.is_some() {
            tab.find_results.len()
        } else {
            tab.entries.len()
        };
        let rows = n.div_ceil(cols);

        div()
            .relative()
            .flex_1()
            .min_h_0()
            // Tracked drop target (see render_list_body) — no flicker.
            .when(
                cx.has_active_drag() && self.drop_hover == Some((pane, None)),
                |s| s.bg(Theme::alpha(theme().accent, 0x22)),
            )
            .on_drop(cx.listener(move |this, drag: &ExternalPaths, _, cx| {
                this.drop_files(pane, pane_dir.clone(), drag.paths().to_vec(), cx);
            }))
            .child(
                uniform_list(
                    ("icons", pane),
                    rows,
                    cx.processor(move |this, range: std::ops::Range<usize>, _w, cx| {
                        let Some(tab) = this.tab_opt(pane) else { return Vec::new() };
                        let find_active = tab.find_query.is_some();
                        let base_dir = tab.current_dir.clone();
                        let n = if find_active {
                            tab.find_results.len()
                        } else {
                            tab.entries.len()
                        };
                        let mut out: Vec<AnyElement> = Vec::with_capacity(range.len());
                        for row in range {
                            let mut cells: Vec<AnyElement> = Vec::with_capacity(cols);
                            for c in 0..cols {
                                let i = row * cols + c;
                                if i >= n {
                                    break;
                                }
                                let tab = this.tab(pane);
                                let entry_ix = if find_active { tab.find_results[i] } else { i };
                                let entry = &tab.entries[entry_ix];
                                let name = entry.name.clone();
                                let is_dir = entry.is_dir;
                                let target = entry.path(&base_dir);
                                let selected = tab.selection.contains(&target);
                                let ctx_active = this.is_ctx_target(&target);
                                let is_cut = this.is_cut_path(&target);
                                let hovered = this.hovered.as_ref().is_some_and(|(p, path)| *p == pane && *path == target);
                                let local = tab.remote.is_none();
                                let cloud = if local { this.cloud_state(&target, is_dir) } else { crate::model::CloudSync::Local };
                                let icon = crate::icon_thumbnail::file_icon(&target, entry, local, cloud, 52., cx);
                                let icon = this.quick_look_icon(pane, &target, icon);
                                cells.push(icon_cell(pane, name, target, icon, is_dir, selected, ctx_active, is_cut,
                                    cell_w, hovered, this.hover_epoch, cx));
                            }
                            out.push(div().flex().w_full().px_2().children(cells).into_any_element());
                        }
                        out
                    }),
                )
                .size_full()
                .track_scroll(scroll)
                .on_scroll_wheel(cx.listener(move |this, _: &ScrollWheelEvent, _, cx| {
                    this.active_pane = pane;
                    this.mark_scrolled(pane, cx);
                    cx.notify()
                })),
            )
            .children(self.scrollbar_thumb(pane, cx))
            // (The filter box is rendered once at the pane level.)
            .into_any_element()
    }

    /// The Column (Miller) view body: cascading folder columns.
    fn render_columns_body(&self, pane: usize, cx: &Context<Self>) -> AnyElement {
        let t = theme();
        let tab = self.tab(pane);
        let mut dirs: Vec<PathBuf> = vec![tab.current_dir.clone()];
        dirs.extend(tab.col_chain.iter().cloned());
        let anchor = tab.anchor.clone();

        let mut cols: Vec<AnyElement> = Vec::new();
        for (i, dir) in dirs.iter().enumerate() {
            let entries = self.pane_column_entries(pane, dir, cx);
            let next_dir = dirs.get(i + 1).cloned();
            let mut rows: Vec<AnyElement> = Vec::new();
            for e in entries.iter() {
                let target = e.path(dir);
                let selected = next_dir.as_deref() == Some(target.as_path())
                    || anchor.as_deref() == Some(target.as_path())
                    || tab.selection.contains(&target);
                let ctx_active = self.is_ctx_target(&target);
                let is_cut = self.is_cut_path(&target);
                let icon = self.quick_look_icon(pane, &target, icon_element(&target, e.is_dir));
                rows.push(column_row(pane, i, &e.name, target, icon, e.is_dir, selected, ctx_active, is_cut, cx));
            }
            let vscroll = self.column_scrolls.borrow_mut().entry((pane, i)).or_default().clone();
            let thumb = static_scrollbar_thumb(&vscroll);
            cols.push(
                div()
                    .id(("col", pane * 100 + i))
                    .relative()
                    .flex_none()
                    .w(px(230.0))
                    .h_full()
                    .border_r_1()
                    .border_color(rgb(t.border))
                    .child(
                        div()
                            .id(("col-scroll", pane * 100 + i))
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&vscroll)
                            .flex()
                            .flex_col()
                            .py_1()
                            .children(rows),
                    )
                    .children(thumb)
                    .into_any_element(),
            );
        }

        // A focused file gets the preview as the last column, filling the free
        // space (Strata-style) — the side inspector steps aside in this view.
        let p = prefs();
        if p.preview && !self.inspector_closed && tab.remote.is_none() {
            if let Some(file) = anchor.as_ref().filter(|a| !a.is_dir()) {
                cols.push(
                    div()
                        .id(("col-preview", pane))
                        .flex_1()
                        .min_w(px(320.0))
                        .h_full()
                        .flex()
                        .flex_col()
                        .p_4()
                        .bg(rgb(t.sidebar))
                        .child(self.render_preview_stack(pane, file, true, cx))
                        .into_any_element(),
                );
            }
        }
        div()
            .id(("columns", pane))
            .flex_1()
            .min_h_0()
            .overflow_x_scroll()
            .track_scroll(&tab.h_scroll)
            .flex()
            .flex_row()
            .children(cols)
            .into_any_element()
    }

    /// The Gallery view body: a large preview on top + a filmstrip below.
    fn render_gallery_body(&mut self, pane: usize, cx: &mut Context<Self>) -> AnyElement {
        let t = theme();
        let tab = self.tab(pane);
        let pane_dir = tab.current_dir.clone();
        let sel = tab.anchor.clone();

        let gallery_bounds = self.gallery_bounds[pane].clone();
        // Top preview area (white page so documents stay readable).
        let preview: AnyElement = match &sel {
            Some(p) => match lookup_preview(p) {
                Some(Some(handle)) => {
                    let (avail_w, avail_h) = gallery_bounds.get();
                    let size = handle.size(0);
                    let (iw, ih) = (size.width.0 as f32, size.height.0 as f32);
                    let (w, h) = fit_gallery_preview_size(iw, ih, avail_w - 16.0, avail_h - 16.0, 560.0);
                    div()
                        .max_w_full()
                        .max_h_full()
                        .when(avail_w > 0.0 && avail_h > 0.0, |el| el.w(px(w + 16.0)).h(px(h + 16.0)))
                        .overflow_hidden()
                        .p_2()
                        .rounded_md()
                        .bg(rgb(0xffffff))
                        .child(img(ImageSource::Render(handle)).size_full().object_fit(ObjectFit::Contain))
                        .into_any_element()
                }
                miss => {
                    // A hidden tab's preview may have been evicted while it was away.
                    if miss.is_none() {
                        if tab.remote.is_some() {
                            self.ensure_remote_preview(pane, p.clone(), cx);
                        } else {
                            self.ensure_gallery_preview(p.clone(), cx);
                        }
                    }
                    icon_element_sized(p, false, 128.0)
                }
            },
            None => div()
                .text_color(rgb(t.text_dim))
                .child(if tab.entries.is_empty() {
                    i18n::s().empty_folder
                } else {
                    i18n::s().select_an_item
                })
                .into_any_element(),
        };

        let tab = self.tab(pane);
        // Keep the filmstrip bounded while allowing keyboard navigation through every item.
        let mut strip: Vec<AnyElement> = Vec::new();
        let filtered = tab.find_query.as_ref().map(|_| tab.find_results.as_slice());
        let count = filtered.map_or(tab.entries.len(), |indices| indices.len());
        let start = tab.gallery_start.min(count.saturating_sub(1) / GALLERY_STRIP_LEN * GALLERY_STRIP_LEN);
        for i in start..count.min(start + GALLERY_STRIP_LEN) {
            let entry = &tab.entries[filtered.map_or(i, |indices| indices[i])];
            let name = entry.name.clone();
            let is_dir = entry.is_dir;
            let target = entry.path(&pane_dir);
            let local = tab.remote.is_none();
            let cloud = if local { self.cloud_state(&target, is_dir) } else { crate::model::CloudSync::Local };
            let icon = crate::icon_thumbnail::file_icon(&target, entry, local, cloud, 44., cx);
            let icon = self.quick_look_icon(pane, &target, icon);
            let selected = tab.selection.contains(&target);
            let nav_t = target.clone();
            let ctx_target = target.clone();
            strip.push(
                div()
                    .id(SharedString::from(format!("film:{}", target.to_string_lossy())))
                    .when_some(
                        entry_opacity(&entry.name, self.is_cut_path(&target), false),
                        |d, alpha| d.opacity(alpha),
                    )
                    .flex_none()
                    .w(px(80.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_1()
                    .p_1()
                    .rounded_md()
                    .cursor_pointer()
                    .when(selected, |s| s.bg(rgb(t.selected)))
                    .hover(|s| s.bg(rgb(t.hover)))
                    .child(icon)
                    .child(div().w_full().truncate().text_center().text_xs().text_color(rgb(t.text_muted)).child(name))
                    .on_mouse_down(MouseButton::Right, cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        this.open_context_menu(pane, ev.position.x.into(), ev.position.y.into(), Some((ctx_target.clone(), is_dir)), cx);
                        cx.stop_propagation();
                    }))
                    .on_mouse_down(MouseButton::Left, cx.listener(move |this, ev: &MouseDownEvent, _, _| {
                        this.drag_candidate = Some((pane, target.clone(), (f32::from(ev.position.x), f32::from(ev.position.y))));
                    }))
                    .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
                        let mods = ev.modifiers();
                        if mods.platform {
                            this.toggle_entry(pane, nav_t.clone(), cx);
                        } else if mods.shift {
                            this.range_select(pane, nav_t.clone(), cx);
                        } else if ev.click_count() >= 2 {
                            this.open_path(pane, nav_t.clone(), is_dir, cx);
                        } else {
                            this.select_entry(pane, nav_t.clone(), cx);
                        }
                    }))
                    .into_any_element(),
            );
        }

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div().relative().flex_1().min_h_0().w_full().overflow_hidden()
                    .flex().items_center().justify_center().p_4()
                    .child(gpui::canvas(move |bounds, window, _| {
                        let available = (
                            (f32::from(bounds.size.width) - 32.0).max(0.0),
                            (f32::from(bounds.size.height) - 32.0).max(0.0),
                        );
                        if gallery_bounds.replace(available) != available {
                            window.request_animation_frame();
                        }
                    }, |_, _, _, _| {}).absolute().inset_0())
                    .child(preview),
            )
            .child(
                div()
                    .id(("filmstrip", pane))
                    .track_scroll(&tab.gallery_scroll)
                    .flex_none()
                    .h(px(108.0))
                    .overflow_x_scroll()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .border_t_1()
                    .border_color(rgb(t.border))
                    .bg(rgb(t.sidebar))
                    .children(strip),
            )
            .into_any_element()
    }

    /// Read-only horizontal scroll indicator for a pane's columns. Returns
    /// `None` when the columns fit (no horizontal overflow).
    /// Geometry of a pane's horizontal scrollbar: (viewport, max scroll,
    /// thumb width, thumb left) — `None` when the columns fit.
    fn hbar_geometry(&self, pane: usize, total_w: f32) -> Option<(f32, f32, f32, f32)> {
        let base = &self.tab(pane).h_scroll;
        let viewport = f64::from(base.bounds().size.width) as f32;
        let max = total_w - viewport;
        if viewport <= 1.0 || max <= 1.0 {
            return None;
        }
        let scrolled = (-(f64::from(base.offset().x) as f32)).clamp(0.0, max);
        let thumb_w = (viewport * viewport / total_w).clamp(28.0, viewport);
        let thumb_left = (viewport - thumb_w) * (scrolled / max);
        Some((viewport, max, thumb_w, thumb_left))
    }

    /// The horizontal scrollbar: drag the thumb, or press the track to jump
    /// there (and keep dragging).
    fn h_scrollbar_thumb(&self, pane: usize, total_w: f32, cx: &Context<Self>) -> Option<AnyElement> {
        let (_, _, thumb_w, thumb_left) = self.hbar_geometry(pane, total_w)?;
        let dragging = self.hbar_drag.is_some_and(|d| d.0 == pane);
        Some(
            div()
                .id(("hbar", pane))
                .absolute()
                .left_0()
                .right_0()
                .bottom_0()
                .h(px(12.0))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        this.begin_hbar_drag(pane, total_w, f32::from(ev.position.x), cx);
                    }),
                )
                .child(
                    div()
                        .absolute()
                        .bottom(px(2.0))
                        .left(px(thumb_left))
                        .h(px(8.0))
                        .w(px(thumb_w))
                        .rounded_full()
                        .bg(Theme::alpha(theme().text, if dragging { 0x66 } else { 0x33 }))
                        .hover(|s| s.bg(Theme::alpha(theme().text, 0x55))),
                )
                .into_any_element(),
        )
    }

    /// Press on the horizontal scrollbar: on the thumb, grab it where it is;
    /// on the track, jump the thumb's center to the cursor first.
    fn begin_hbar_drag(&mut self, pane: usize, total_w: f32, x: f32, cx: &mut Context<Self>) {
        let Some((viewport, max, thumb_w, thumb_left)) = self.hbar_geometry(pane, total_w) else {
            return;
        };
        self.active_pane = pane;
        let h = self.tab(pane).h_scroll.clone();
        let origin = f64::from(h.bounds().origin.x) as f32;
        let local = x - origin;
        let travel = (viewport - thumb_w).max(1.0);
        let mut scrolled = (-(f64::from(h.offset().x) as f32)).clamp(0.0, max);
        if local < thumb_left || local > thumb_left + thumb_w {
            let left = (local - thumb_w / 2.0).clamp(0.0, travel);
            scrolled = left / travel * max;
            let y = h.offset().y;
            h.set_offset(point(px(-scrolled), y));
        }
        self.hbar_drag = Some((pane, x, scrolled));
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn update_hbar_drag(&mut self, x: f32, cx: &mut Context<Self>) {
        let Some((pane, start_x, start_scrolled)) = self.hbar_drag else { return };
        if !self.pane_has_tabs(pane) {
            return;
        }
        let fw = self.fitted_widths(pane);
        let total_w = fw.name + fw.kind + fw.date + fw.size + 24.0;
        let Some((viewport, max, thumb_w, _)) = self.hbar_geometry(pane, total_w) else { return };
        let travel = (viewport - thumb_w).max(1.0);
        let scrolled = (start_scrolled + (x - start_x) * (max / travel)).clamp(0.0, max);
        let h = self.tab(pane).h_scroll.clone();
        let y = h.offset().y;
        h.set_offset(point(px(-scrolled), y));
        cx.notify();
    }

    /// The non-scrolling header row with labels and drag-to-resize handles.
    fn column_header(&self, pane: usize, cx: &Context<Self>) -> impl IntoElement {
        let w = self.fitted_widths(pane);
        let key = self.tab(pane).sort_key;
        let asc = self.tab(pane).sort_asc;
        div()
            .flex()
            .items_center()
            .flex_none()
            .px_3()
            .py_1()
            .text_xs()
            .text_color(rgb(theme().text_dim))
            .border_b_1()
            .border_color(rgb(theme().border))
            .child(header_cell(pane, Column::Name.label(), w.name, Column::Name, SortKey::Name, ICON_W + 8.0, false, key, asc, cx))
            .child(header_cell(pane, Column::Kind.label(), w.kind, Column::Kind, SortKey::Kind, 0.0, false, key, asc, cx))
            .child(header_cell(pane, Column::Date.label(), w.date, Column::Date, SortKey::Modified, 0.0, false, key, asc, cx))
            .child(header_cell(pane, Column::Size.label(), w.size, Column::Size, SortKey::Size, 0.0, true, key, asc, cx))
            // Slack space after the last column.
            .child(div().flex_1())
    }
}
