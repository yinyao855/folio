use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use gpui::{
    Animation, AnimationExt, AnyElement, App, ClickEvent, Context, CursorStyle, div, ElementId,
    ExternalPaths, MouseButton, MouseDownEvent, prelude::*, px, rgb, rgba, SharedString, Window,
};

use crate::i18n;
use crate::app::Folio;
use crate::fs_listing::cached_is_dir;
use crate::keymap::char_byte;
use crate::macos::{icon_element, icon_element_sized, sidebar_icon};
use crate::model::{
    BookmarkDrag, FolderDrag, FOLDER_DRAG_LIVE, Column, ColumnWidths, display_path, format_date, format_size, ICON_W,
    kind_display_label, path_label, RENAME_ERR_COLOR, ROW_H, SidebarTarget, SortKey, TabDragPreview,
    TITLEBAR_H, TooltipView,
};
use crate::theme::{menu_style, Theme, theme};

/// A header cell: a clickable sort label plus a drag handle on its right edge
/// that resizes the column. `left_pad` aligns the Name label past the row icon;
/// `align_right` right-justifies (for Size).
#[allow(clippy::too_many_arguments)]
pub(crate) fn header_cell(
    pane: usize,
    label: &str,
    width: f32,
    col: Column,
    sort: SortKey,
    left_pad: f32,
    align_right: bool,
    cur_key: SortKey,
    cur_asc: bool,
    cx: &Context<Folio>,
) -> impl IntoElement {
    let active = cur_key == sort;
    let arrow = if active {
        if cur_asc { " ▲" } else { " ▼" }
    } else {
        ""
    };
    let mut label_box = div()
        .id(("hdr", pane * 10 + col.key()))
        .flex_1()
        .min_w_0()
        .truncate()
        .cursor_pointer()
        .when(active, |s| s.text_color(rgb(theme().text)))
        .hover(|s| s.text_color(rgb(theme().text)))
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            this.set_sort(pane, sort, cx);
        }));
    if left_pad > 0.0 {
        label_box = label_box.pl(px(left_pad));
    }
    if align_right {
        label_box = label_box.flex().justify_end().pr_2();
    }

    div()
        .flex_none()
        .w(px(width))
        .h_full()
        .flex()
        .items_center()
        .child(label_box.child(format!("{label}{arrow}")))
        // Drag handle: a wide grab zone centered on a visible 1px divider line.
        .child(
            div()
                .id(("resize", col.key()))
                .flex_none()
                .w(px(11.0))
                .h_full()
                .flex()
                .justify_center()
                .cursor(CursorStyle::ResizeLeftRight)
                .child(div().w(px(1.0)).h_full().bg(rgb(theme().border_strong)))
                .hover(|s| s.bg(rgb(theme().selected)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        this.begin_resize(pane, col, f32::from(ev.position.x));
                        cx.notify();
                    }),
                ),
        )
}

/// Keep the row's click and disclosure controls usable alongside folder drags.
pub(crate) fn folder_drag_row(
    row: gpui::Stateful<gpui::Div>, path: PathBuf, bookmark_index: Option<usize>, label: String,
) -> gpui::Stateful<gpui::Div> {
    row.on_drag(FolderDrag { path, bookmark_index }, move |_, _, _, cx| {
        FOLDER_DRAG_LIVE.store(true, std::sync::atomic::Ordering::Relaxed);
        cx.new(|_| TabDragPreview { label: label.clone() })
    })
}

/// Build a sidebar nav item that navigates to `target`, and push it onto `items`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn push_nav(
    items: &mut Vec<AnyElement>,
    cx: &Context<Folio>,
    key: &mut usize,
    label: String,
    icon_key: String,
    target: PathBuf,
    current: &Path,
    collapsed: bool,
) {
    *key += 1;
    let active = target.as_path() == current;
    let nav_target = target.clone();
    // Tooltip: the friendly path (`~/Documents/Projects`). When expanded the
    // label is already visible, so lead with it for clarity.
    let path_str = display_path(&target);
    let tooltip = if collapsed || path_str == label {
        format!("{label}\n{path_str}")
    } else {
        path_str
    };
    let drag_label = label.clone();
    let item = nav_item(
        label,
        tooltip,
        sidebar_icon(&icon_key, 16.0),
        *key,
        active,
        collapsed,
        cx.listener(move |this, _: &ClickEvent, _, cx| {
            this.navigate_to(nav_target.clone(), cx);
        }),
        |_, _, _| {},
        None,
    );
    let item = folder_drag_row(item, target, None, drag_label);
    items.push(item.into_any_element());
}

/// A mounted volume row in the sidebar: navigates like [`push_nav`], with a ⏏
/// button and a right-click menu (Open / Eject).
#[allow(clippy::too_many_arguments)]
pub(crate) fn push_volume_nav(
    items: &mut Vec<AnyElement>,
    cx: &Context<Folio>,
    key: &mut usize,
    label: String,
    target: PathBuf,
    current: &Path,
    collapsed: bool,
) {
    *key += 1;
    let t = theme();
    let active = target.as_path() == current;
    let tooltip = format!("{label}\n{}", display_path(&target));
    let nav_target = target.clone();
    let right_target = target.clone();
    let eject_target = target.clone();
    let eject = div()
        .id(("eject", *key))
        .flex_none()
        .px_1()
        .rounded_sm()
        .text_color(rgb(t.text_dim))
        .hover(|s| s.bg(rgb(t.selected)).text_color(rgb(t.text)))
        .child("\u{23cf}")
        .tooltip(tip(i18n::fmt_eject(&label)))
        // Keep the row's own click (navigate) from firing underneath.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            this.eject_volume(eject_target.clone(), cx);
        }))
        .into_any_element();
    let drag_label = label.clone();
    let item = nav_item(
        label,
        tooltip,
        sidebar_icon(&target.to_string_lossy(), 16.0),
        *key,
        active,
        collapsed,
        cx.listener(move |this, _: &ClickEvent, _, cx| {
            this.navigate_to(nav_target.clone(), cx);
        }),
        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
            let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
            this.open_sidebar_menu(x, y, SidebarTarget::Volume(right_target.clone()), cx);
            cx.stop_propagation();
        }),
        Some(eject),
    );
    let item = folder_drag_row(item, target, None, drag_label);
    items.push(item.into_any_element());
}

/// Like [`push_nav`] but for a bookmark, which may be a file or a folder:
/// folders navigate, files open in their default app, and the icon reflects the
/// file type.
#[allow(clippy::too_many_arguments)]
pub(crate) fn push_bookmark_nav(
    items: &mut Vec<AnyElement>,
    cx: &Context<Folio>,
    key: &mut usize,
    index: usize,
    target: PathBuf,
    current: &Path,
    collapsed: bool,
) {
    *key += 1;
    let is_dir = cached_is_dir(&target);
    let active = is_dir && target.as_path() == current;
    let label = path_label(&target);
    let path_str = display_path(&target);
    let tooltip = if collapsed || path_str == label {
        format!("{label}\n{path_str}")
    } else {
        path_str
    };
    let nav_target = target.clone();
    let right_target = target.clone();
    let item = nav_item(
        label,
        tooltip,
        icon_element(&target, is_dir),
        *key,
        active,
        collapsed,
        cx.listener(move |this, _: &ClickEvent, _, cx| {
            if nav_target.is_dir() {
                this.navigate_to(nav_target.clone(), cx);
            } else {
                let _ = Command::new("open").arg(&nav_target).spawn();
            }
        }),
        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
            let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
            this.open_sidebar_menu(x, y, SidebarTarget::Bookmark(right_target.clone()), cx);
            cx.stop_propagation();
        }),
        None,
    );
    // Drag a bookmark onto another to move it there.
    let drag_label = path_label(&target);
    let item = if is_dir {
        folder_drag_row(item, target, Some(index), drag_label)
    } else {
        item.on_drag(BookmarkDrag(index), move |_, _, _, cx| {
            cx.new(|_| TabDragPreview { label: drag_label.clone() })
        })
    };
    items.push(item
        .drag_over::<BookmarkDrag>(|s, _, _, _| s.bg(Theme::alpha(theme().accent, 0x33)))
        .drag_over::<FolderDrag>(|s, from, _, _| {
            if from.bookmark_index.is_some() { s.bg(Theme::alpha(theme().accent, 0x33)) } else { s }
        })
        .on_drop(cx.listener(move |this, from: &BookmarkDrag, _, cx| {
            this.move_bookmark(from.0, index, cx);
        }))
        .on_drop(cx.listener(move |this, from: &FolderDrag, _, cx| {
            crate::model::clear_drag_flags();
            if let Some(src) = from.bookmark_index {
                this.move_bookmark(src, index, cx);
            }
        }))
        .into_any_element());
}

/// A group member row: click opens/navigates, right-click offers "Remove from
/// Group". `gidx` is the owning group's index.
#[allow(clippy::too_many_arguments)]
pub(crate) fn push_group_member(
    items: &mut Vec<AnyElement>,
    cx: &Context<Folio>,
    key: &mut usize,
    gidx: usize,
    target: PathBuf,
    current: &Path,
    collapsed: bool,
) {
    *key += 1;
    let is_dir = cached_is_dir(&target);
    let active = is_dir && target.as_path() == current;
    let label = path_label(&target);
    let path_str = display_path(&target);
    let tooltip = if collapsed || path_str == label {
        format!("{label}\n{path_str}")
    } else {
        path_str
    };
    let nav_target = target.clone();
    let right_target = target.clone();
    let drag_label = label.clone();
    let item = nav_item(
        label,
        tooltip,
        icon_element(&target, is_dir),
        *key,
        active,
        collapsed,
        cx.listener(move |this, _: &ClickEvent, _, cx| {
            if nav_target.is_dir() {
                this.navigate_to(nav_target.clone(), cx);
            } else {
                let _ = Command::new("open").arg(&nav_target).spawn();
            }
        }),
        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
            let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
            this.open_sidebar_menu(
                x,
                y,
                SidebarTarget::GroupMember(gidx, right_target.clone()),
                cx,
            );
            cx.stop_propagation();
        }),
        None,
    );
    let item = item.when(is_dir, |row| folder_drag_row(row, target, None, drag_label));
    items.push(item.into_any_element());
}

/// A 1px separator used between sections in the collapsed rail.
pub(crate) fn push_divider(items: &mut Vec<AnyElement>) {
    items.push(
        div()
            .mx_2()
            .my_1()
            .h(px(1.0))
            .bg(rgb(theme().border))
            .into_any_element(),
    );
}

/// A back/forward navigation arrow. Dimmed and inert when `enabled` is false.
pub(crate) fn nav_arrow(
    id: impl Into<ElementId>,
    glyph: &'static str,
    tooltip: &'static str,
    enabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let t = theme();
    let base = div()
        .id(id)
        .flex_none()
        .w(px(22.0))
        .h(px(22.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded_md()
        .text_color(if enabled { rgb(t.text) } else { rgb(t.text_dim) })
        .child(glyph)
        .tooltip(tip(tooltip));
    if enabled {
        base.cursor_pointer()
            .hover(|s| s.bg(rgb(t.hover)))
            .on_click(on_click)
            .into_any_element()
    } else {
        base.into_any_element()
    }
}

/// One clickable breadcrumb segment that navigates `pane` to `full` when clicked.
pub(crate) fn breadcrumb_seg(
    key: usize,
    pane: usize,
    label: String,
    full: PathBuf,
    active: bool,
    // The crumb for the pane's CURRENT directory: clicking it would only
    // re-navigate to where you already are, so it opens the command palette
    // targeted at that folder instead (Copy path / Reveal / new tab / …).
    is_current: bool,
    cx: &Context<Folio>,
) -> AnyElement {
    let t = theme();
    div()
        .id(("crumb", key))
        .flex_none()
        .px_1()
        .h(px(20.0))
        .flex()
        .items_center()
        .rounded_md()
        .cursor_pointer()
        .text_color(if active { rgb(t.text) } else { rgb(t.text_dim) })
        .hover(|s| s.bg(rgb(t.hover)).text_color(rgb(t.text)))
        .child(label)
        .when(is_current, |d| d.tooltip(tip(i18n::s().folder_actions)))
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            if is_current {
                this.open_palette_for_path(pane, full.clone(), window, cx);
            } else {
                this.navigate_in(pane, full.clone(), cx);
            }
            cx.stop_propagation();
        }))
        .into_any_element()
}

/// The "/" divider between breadcrumb segments.
pub(crate) fn breadcrumb_sep() -> AnyElement {
    div()
        .flex_none()
        .px(px(2.0))
        .text_color(rgb(theme().text_dim))
        .child("/")
        .into_any_element()
}

pub(crate) fn ctx_item(
    label: &'static str,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(label)
        .flex()
        .items_center()
        .mx_1()
        .px_3()
        .py_1()
        .rounded_md()
        .cursor_pointer()
        .text_color(rgb(menu_style().text))
        .hover(|s| s.bg(rgb(theme().selected)))
        .child(label)
        .on_click(on_click)
}


pub(crate) fn ctx_separator() -> impl IntoElement {
    div().my_1().mx_2().h(px(1.0)).bg(rgb(theme().border_strong))
}




/// A non-interactive, dimmed context-menu row.
pub(crate) fn ctx_disabled(label: &'static str) -> impl IntoElement {
    div()
        .mx_1()
        .px_3()
        .py_1()
        .text_color(rgb(theme().text_dim))
        .child(label)
}

/// Make a scroller ignore the other axis's wheel delta (gpui maps a pure
/// x-swipe onto y — and vice versa — for single-axis scrollers by default).
pub(crate) fn restrict_scroll_axis<E: Styled>(mut e: E) -> E {
    e.style().restrict_scroll_to_axis = Some(true);
    e
}

/// Dimmed full-window backdrop for a modal card; clicking it runs `on_dismiss`.
pub(crate) fn modal_backdrop(on_dismiss: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static) -> gpui::Div {
    div()
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .bottom_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(rgba(0x00000066))
        .occlude()
        .on_mouse_down(MouseButton::Left, on_dismiss)
}

pub(crate) fn modal_card(width: f32) -> gpui::Div {
    div()
        .w(px(width))
        .flex()
        .flex_col()
        .gap_3()
        .p_5()
        .rounded_lg()
        .bg(rgb(theme().surface))
        .shadow_lg()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

pub(crate) fn bordered_modal_card(width: f32) -> gpui::Div {
    modal_card(width).border_1().border_color(rgb(theme().border_strong))
}

pub(crate) fn dialog_actions() -> gpui::Div {
    div().flex().justify_end().gap_2()
}

pub(crate) fn dialog_button(id: &'static str, label: &'static str) -> gpui::Stateful<gpui::Div> {
    div().id(id).px_3().py_1().rounded_md().child(label)
}

pub(crate) fn dialog_cancel_button(id: &'static str) -> gpui::Stateful<gpui::Div> {
    let t = theme();
    dialog_button(id, i18n::s().cancel)
        .cursor_pointer()
        .text_color(rgb(t.text))
        .bg(rgb(t.hover))
        .hover(|style| style.bg(rgb(t.selected)))
}

pub(crate) fn dialog_primary_button(id: &'static str, label: &'static str) -> gpui::Stateful<gpui::Div> {
    let t = theme();
    dialog_button(id, label)
        .cursor_pointer()
        .text_color(rgb(0xffffff))
        .bg(rgb(t.accent))
        .hover(|style| style.bg(Theme::alpha(t.accent, 0xdd)))
}

/// Sidebar navigation row with optional trailing content in the expanded rail.
#[allow(clippy::too_many_arguments)]
fn nav_item(
    label: String,
    tooltip: String,
    icon: AnyElement,
    key: usize,
    active: bool,
    collapsed: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_right: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    trailing: Option<AnyElement>,
) -> gpui::Stateful<gpui::Div> {
    let t = theme();
    let mut base = div()
        .id(("nav", key))
        .flex()
        .items_center()
        .rounded_md()
        .cursor_pointer()
        .text_color(rgb(if active { t.text } else { t.text_muted }));
    base = if collapsed {
        base.mx_1().px_0().py_1().justify_center()
    } else {
        base.mx_2().px_2().py_1().gap_2()
    };
    let base = if active {
        base.bg(rgb(t.surface))
    } else {
        base.hover(|s| s.bg(rgb(t.hover)))
            .active(|s| s.bg(rgb(t.selected)))
    };
    let base = base.child(icon);
    let base = if collapsed {
        base
    } else {
        base.child(div().flex_1().min_w_0().overflow_hidden().child(label))
            .children(trailing)
    };
    base.tooltip(tip(tooltip))
        .on_click(on_click)
        .on_mouse_down(MouseButton::Right, on_right)
}

/// A "key chip + label" pair for the palette's footer hints ("↩ Open file").
pub(crate) fn palette_hint(key: &'static str, label: &'static str) -> impl IntoElement {
    let t = theme();
    div()
        .flex()
        .items_center()
        .gap_1()
        .child(
            div()
                .px_1()
                .rounded_sm()
                .bg(Theme::alpha(t.text_dim, 0x22))
                .text_color(rgb(t.text_muted))
                .child(key),
        )
        .child(label)
}

pub(crate) fn empty_hint(text: &str) -> impl IntoElement {
    div()
        .px_3()
        .py_1()
        .text_color(rgb(theme().text_dim))
        .child(text.to_string())
}

/// Whether an entry name represents a hidden dotfile or dotfolder (excluding `.` and `..`).
pub(crate) fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.') && name != "." && name != ".."
}

/// Visual opacity for an item row or cell.
/// - Active inline rename stays at full opacity (`None`) for readability.
/// - Cut and hidden: `Some(0.38)`
/// - Cut: `Some(0.45)`
/// - Hidden: `Some(0.58)`
/// - Normal item (including `..`): `None`
pub(crate) fn entry_opacity(name: &str, is_cut: bool, renaming: bool) -> Option<f32> {
    if renaming {
        None
    } else if is_cut && is_hidden_name(name) {
        Some(0.38)
    } else if is_cut {
        Some(0.45)
    } else if is_hidden_name(name) {
        Some(0.58)
    } else {
        None
    }
}

/// One clickable listing row in the main pane: icon · name · kind · date · size.
#[allow(clippy::too_many_arguments)]
pub(crate) fn file_row(
    name: &str,
    is_dir: bool,
    size: u64,
    // For folders: the recursively-summed size once computed (else None → "--").
    folder_size: Option<u64>,
    modified: Option<SystemTime>,
    loaded: bool,
    key: usize,
    selected: bool,
    // True while this row is the open right-click menu's target — keep it looking
    // hovered even though the cursor is over the menu backdrop.
    ctx_active: bool,
    is_cut: bool,
    widths: ColumnWidths,
    icon: AnyElement,
    // Drag-and-drop: `accept_drop` true => it's a drop target (a folder or the
    // ".." row) that runs `on_drop_file` when files are dropped on it.
    accept_drop: bool,
    // True while the tracked drag target is this row's folder: highlights the
    // name cell (driven by Folio::drop_hover, not gpui's drag hover).
    drop_hilite: bool,
    // When Some, this row is being renamed: the name shows as an editable field
    // with (text, cursor char-index, selection-anchor char-index, invalid).
    // Invalid names render the field in red (the pane shows the reason).
    rename_text: Option<(String, usize, Option<usize>, bool)>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_right: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    on_drop_file: impl Fn(&ExternalPaths, &mut Window, &mut App) + 'static,
    // Left-press handler: records a drag candidate + stops marquee propagation.
    on_press: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    // Hover tracking, so Enter can rename the row under the mouse.
    on_hover_row: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let t = theme();
    let kind = kind_display_label(name, is_dir);
    let name_color = if is_dir { t.accent } else { t.text };
    let meta_color = rgb(t.text_muted);
    // The name element: an editable field while renaming, else the label.
    let name_el: AnyElement = match &rename_text {
        Some((txt, cursor, anchor, invalid)) => {
            let edge = if *invalid { RENAME_ERR_COLOR } else { t.accent };
            let field = div()
                .flex_1()
                .min_w_0()
                .px_1()
                .rounded_sm()
                .bg(rgb(t.bg))
                .border_1()
                .border_color(rgb(edge))
                .text_color(rgb(if *invalid { RENAME_ERR_COLOR } else { t.text }))
                .flex()
                .items_center();
            let n = txt.chars().count();
            let cursor = (*cursor).min(n);
            let sel = anchor
                .filter(|&a| a != cursor)
                .map(|a| (a.min(cursor), a.max(cursor)));
            if let Some((lo, hi)) = sel {
                // Highlighted selection between the plain head and tail.
                let (bl, bh) = (char_byte(txt, lo), char_byte(txt, hi));
                field
                    .child(div().flex_none().child(txt[..bl].to_string()))
                    .child(
                        div()
                            .flex_none()
                            .bg(Theme::alpha(edge, 0x66))
                            .rounded_sm()
                            .child(txt[bl..bh].to_string()),
                    )
                    .child(div().flex_none().child(txt[bh..].to_string()))
                    .into_any_element()
            } else {
                // Static caret at the cursor position.
                let b = char_byte(txt, cursor);
                field
                    .child(div().flex_none().child(txt[..b].to_string()))
                    .child(div().flex_none().w(px(1.5)).h(px(14.0)).bg(rgb(t.text)))
                    .child(div().flex_none().child(txt[b..].to_string()))
                    .into_any_element()
            }
        }
        None => div()
            .flex_1()
            .min_w_0()
            .truncate()
            .text_color(rgb(name_color))
            .child(name.to_string())
            .into_any_element(),
    };

    div()
        .id(("row", key))
        .when_some(
            entry_opacity(name, is_cut, rename_text.is_some()),
            |d, alpha| d.opacity(alpha),
        )
        .flex()
        .items_center()
        .px_3()
        .h(px(ROW_H))
        .cursor_pointer()
        .when(selected, |s| s.bg(rgb(t.selected)))
        .when(ctx_active && !selected, |s| s.bg(rgb(t.hover)))
        .hover(|s| s.bg(rgb(t.hover)))
        // Instant press feedback (the click action lands on mouse-up).
        .active(|s| s.bg(rgb(t.selected)))
        .on_hover(on_hover_row)
        // Name (icon + label). Long names truncate with an ellipsis. Only this
        // cell is the "drop into this folder" target — dropping further along
        // the row (Kind/Date/Size) falls through to the pane and lands in the
        // current directory instead, like Finder. It's also the only cell whose
        // press starts a FILE drag (candidate promoted to a native OS drag on
        // move); presses on Kind/Date/Size fall through to the list behind, so
        // a rubber-band marquee can start from a row's non-name area even in a
        // folder whose rows fill the whole viewport — like Finder.
        .child(
            div()
                .flex_none()
                .w(px(widths.name))
                .flex()
                .items_center()
                .gap_2()
                .pr_2()
                .on_mouse_down(MouseButton::Left, on_press)
                .when(accept_drop, |c| c.rounded_sm().on_drop(on_drop_file))
                .when(drop_hilite, |c| c.bg(rgb(theme().selected)))
                .child(
                    div()
                        .flex_none()
                        .w(px(ICON_W))
                        .flex()
                        .justify_center()
                        .child(icon),
                )
                .child(name_el),
        )
        // Kind.
        .child(
            div()
                .flex_none()
                .w(px(widths.kind))
                .pr_3()
                .truncate()
                .text_color(meta_color)
                .child(kind),
        )
        // Date modified ("--" until the background metadata pass fills it in).
        .child(
            div()
                .flex_none()
                .w(px(widths.date))
                .pr_3()
                .truncate()
                .text_color(meta_color)
                .child(if loaded { format_date(modified) } else { "--".to_string() }),
        )
        // Size (right-aligned).
        .child(
            div()
                .flex_none()
                .w(px(widths.size))
                .flex()
                .justify_end()
                .text_color(meta_color)
                .child(if !loaded {
                    "--".to_string()
                } else if is_dir {
                    // Folder size once summed; sentinel/none → "--".
                    match folder_size {
                        Some(s) if s != u64::MAX => format_size(false, s),
                        _ => "--".to_string(),
                    }
                } else {
                    format_size(is_dir, size)
                }),
        )
        // Slack space after the last column (keeps row hover full-width).
        .child(div().flex_1())
        .on_click(on_click)
        .on_mouse_down(MouseButton::Right, on_right)
}

pub(crate) fn icon_label_overflow_px(name: &str, avail_w: f32) -> f32 {
    let width: f32 = name.chars().map(|c| if c > '\u{2E7F}' { 12.5 } else { 6.8 }).sum();
    (width - avail_w).max(0.0)
}

/// One cell in the Icons view: a large icon above a (truncated) name, with the
/// same click / drag / drop / context-menu behavior as a list row.
pub(crate) fn icon_cell(
    pane: usize,
    name: String,
    target: PathBuf,
    is_dir: bool,
    selected: bool,
    ctx_active: bool,
    is_cut: bool,
    cell_w: f32,
    is_hovered: bool,
    hover_epoch: u64,
    cx: &Context<Folio>,
) -> AnyElement {
    let t = theme();
    let press_t = target.clone();
    let drop_t = target.clone();
    let ctx_t = target.clone();
    let click_t = target.clone();
    let hover_t = target.clone();
    let opacity = entry_opacity(&name, is_cut, false);
    let overflow = icon_label_overflow_px(&name, (cell_w - 16.0).max(20.0));
    let label = div().w_full().text_xs().text_color(rgb(if is_dir { t.accent } else { t.text }));
    let label = if is_hovered && overflow > 2.0 {
        let dur_ms = (overflow / 35.0 * 1000.0 + 1400.0).clamp(2400.0, 9000.0) as u64;
        label.overflow_hidden().child(
            div().relative().flex().whitespace_nowrap().child(name).with_animation(
                ("icon-marquee", hover_epoch),
                Animation::new(Duration::from_millis(dur_ms)).repeat(),
                move |el, t| {
                    let progress = if t <= 0.60 {
                        ((t - 0.15) / 0.45).clamp(0.0, 1.0)
                    } else {
                        ((1.0 - t) / 0.25).clamp(0.0, 1.0)
                    };
                    let eased = progress * progress * (3.0 - 2.0 * progress);
                    el.left(px(-(overflow + 8.0) * eased))
                },
            ),
        )
    } else {
        label.truncate().text_center().child(name)
    };
    let mut cell = div()
        .id(SharedString::from(format!("cell:{}", target.to_string_lossy())))
        .when_some(opacity, |d, alpha| {
            d.opacity(alpha)
        })
        .flex_none()
        .w(px(cell_w))
        .flex()
        .flex_col()
        .items_center()
        .gap_1()
        .p_2()
        .rounded_md()
        .cursor_pointer()
        .when(selected, |s| s.bg(rgb(t.selected)))
        .when(ctx_active && !selected, |s| s.bg(rgb(t.hover)))
        .hover(|s| s.bg(rgb(t.hover)))
        // Instant press feedback (the click action lands on mouse-up).
        .active(|s| s.bg(rgb(t.selected)))
        // Track the hovered item so Enter renames the cell under the mouse.
        .on_hover(cx.listener(move |this, on: &bool, _, cx| {
            this.hover_entry(pane, &hover_t, *on, cx);
        }))
        // Press records a drag candidate; moving past the threshold starts a
        // native OS drag (drop into Finder / other apps or back into Folio).
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
                this.drag_candidate = Some((pane, press_t.clone(), (x, y)));
                cx.stop_propagation();
            }),
        )
        .child(
            div()
                .h(px(56.0))
                .flex()
                .items_center()
                .child(icon_element_sized(&target, is_dir, 52.0)),
        )
        .child(label)
        .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
            this.click_entry(pane, click_t.clone(), is_dir, ev, cx);
        }))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
                this.open_context_menu(pane, x, y, Some((ctx_t.clone(), is_dir)), cx);
                cx.stop_propagation();
            }),
        );
    if is_dir {
        cell = cell
            .drag_over::<ExternalPaths>(|s, _, _, _| s.bg(rgb(theme().selected)))
            .on_drop(cx.listener(move |this, d: &ExternalPaths, _, cx| {
                this.drop_files(pane, drop_t.clone(), d.paths().to_vec(), cx);
            }));
    }
    cell.into_any_element()
}

/// One row in a Column-view column: icon · name · (chevron for folders).
pub(crate) fn column_row(
    pane: usize,
    col_index: usize,
    name: &str,
    target: PathBuf,
    is_dir: bool,
    selected: bool,
    ctx_active: bool,
    is_cut: bool,
    cx: &Context<Folio>,
) -> AnyElement {
    let t = theme();
    let icon = icon_element(&target, is_dir);
    let click_t = target.clone();
    let ctx_t = target.clone();
    div()
        .id(SharedString::from(format!("colrow:{col_index}:{}", target.to_string_lossy())))
        .when_some(entry_opacity(name, is_cut, false), |d, alpha| {
            d.opacity(alpha)
        })
        .flex()
        .items_center()
        .gap_2()
        .px_2()
        .h(px(ROW_H))
        .cursor_pointer()
        .when(selected, |s| s.bg(rgb(t.selected)))
        .when(ctx_active && !selected, |s| s.bg(rgb(t.hover)))
        .hover(|s| s.bg(rgb(t.hover)))
        .child(div().flex_none().w(px(ICON_W)).flex().justify_center().child(icon))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(rgb(if is_dir { t.accent } else { t.text }))
                .child(name.to_string()),
        )
        .when(is_dir, |r| {
            r.child(div().flex_none().text_color(rgb(t.text_dim)).child("›"))
        })
        .on_mouse_down(MouseButton::Left, cx.listener(move |this, ev: &MouseDownEvent, _, _| {
            this.drag_candidate = Some((pane, target.clone(), (f32::from(ev.position.x), f32::from(ev.position.y))));
        }))
        .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
            this.column_click(pane, col_index, click_t.clone(), is_dir, ev, cx);
        }))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
                this.open_context_menu(pane, x, y, Some((ctx_t.clone(), is_dir)), cx);
                cx.stop_propagation();
            }),
        )
        .into_any_element()
}

/// A section header row in a grouped List view: "Kind  ·  N items".
pub(crate) fn group_header_row(label: &str, count: usize, widths: ColumnWidths) -> impl IntoElement {
    let _ = widths;
    div()
        .flex()
        .items_center()
        .flex_none()
        .w_full()
        .h(px(ROW_H))
        .px_3()
        .gap_2()
        .bg(Theme::alpha(theme().border, 0x55))
        .text_xs()
        .child(div().text_color(rgb(theme().text)).child(label.to_string()))
        .child(div().text_color(rgb(theme().text_dim)).child(i18n::fmt_items(count)))
}

thread_local! {
    /// Render timestamps from the last second, for the FPS meter.
    static FRAME_TIMES: RefCell<std::collections::VecDeque<Instant>> =
        const { RefCell::new(std::collections::VecDeque::new()) };
}

/// Record this render and return how many happened in the last second.
fn fps_sample() -> usize {
    let now = Instant::now();
    FRAME_TIMES.with(|q| {
        let mut q = q.borrow_mut();
        q.push_back(now);
        while q.front().is_some_and(|t| now.duration_since(*t) > Duration::from_secs(1)) {
            q.pop_front();
        }
        q.len()
    })
}

/// The live FPS readout (Settings → "Frame rate meter"). The repeating no-op
/// animation forces a redraw every vsync, so the number reflects the real
/// achievable frame rate rather than going stale between repaints.
pub(crate) fn fps_overlay() -> AnyElement {
    let fps = fps_sample();
    let color = if fps >= 55 {
        rgb(0x4ade80) // green: smooth
    } else if fps >= 30 {
        rgb(0xfacc15) // yellow: noticeable
    } else {
        rgb(0xf87171) // red: janky
    };
    div()
        .absolute()
        .top(px(TITLEBAR_H + 8.0))
        .right(px(12.0))
        .px_2()
        .py_1()
        .rounded_md()
        .bg(rgba(0x000000aa))
        .text_xs()
        .text_color(color)
        .child(format!("{fps} fps"))
        .with_animation(
            "fps-tick",
            Animation::new(Duration::from_millis(100)).repeat(),
            |el, _| el,
        )
        .into_any_element()
}

thread_local! {
    /// Persistent vertical scroll handles for Column view, keyed by (pane,
    /// column index) so each column keeps its scroll position across frames and
    /// we can read its offset to draw a scrollbar thumb.
    static COL_SCROLLS: RefCell<HashMap<(usize, usize), gpui::ScrollHandle>> =
        RefCell::new(HashMap::new());
}

/// The persistent scroll handle for one Column-view column.
pub(crate) fn col_scroll(pane: usize, col: usize) -> gpui::ScrollHandle {
    COL_SCROLLS.with(|m| {
        m.borrow_mut()
            .entry((pane, col))
            .or_insert_with(gpui::ScrollHandle::new)
            .clone()
    })
}

/// A minimal, non-interactive vertical scrollbar thumb for any tracked
/// `ScrollHandle`. Returns `None` when the content fits (nothing to scroll).
/// Used by the palette, Settings, and column view (the main list has its own
/// richer draggable/fading bar).
pub(crate) fn static_scrollbar_thumb(base: &gpui::ScrollHandle) -> Option<AnyElement> {
    let viewport = f64::from(base.bounds().size.height) as f32;
    let max = f64::from(base.max_offset().height) as f32;
    if viewport <= 1.0 || max <= 1.0 {
        return None;
    }
    let scrolled = (-(f64::from(base.offset().y) as f32)).clamp(0.0, max);
    let content = viewport + max;
    let thumb_h = (viewport * viewport / content).clamp(20.0, viewport);
    let thumb_top = (viewport - thumb_h) * (scrolled / max);
    Some(
        div()
            .absolute()
            .top(px(thumb_top))
            .right(px(2.0))
            .w(px(6.0))
            .h(px(thumb_h))
            .rounded_full()
            .bg(Theme::alpha(theme().text, 0x44))
            .into_any_element(),
    )
}

/// Build a `.tooltip(...)` callback showing `text` in a small floating label.
pub(crate) fn tip(text: impl Into<String>) -> impl Fn(&mut Window, &mut App) -> gpui::AnyView + 'static {
    let text = text.into();
    move |_, cx| cx.new(|_| TooltipView { text: text.clone() }).into()
}
