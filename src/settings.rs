use std::cell::RefCell;
use std::process::Command;
use std::sync::atomic::Ordering;

use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, div, FocusHandle, FontWeight, ImageSource, img,
    KeyDownEvent, PathPromptOptions, point, prelude::*, px, rgb, ScrollHandle, SharedString, size,
    TitlebarOptions, Window, WindowBounds, WindowOptions,
};

use crate::i18n;
use crate::{
    DEFAULT_FOLDER_APP, default_folder_app_cached, is_default_folder_app, MAIN_VIEW, RECENTS_CAP,
    set_default_folder_app,
};
use crate::config::{
    fetch_latest_tag, parse_version, store_icon_bg_image, UpdateCheck, UpdateCheckGlobal,
};
use crate::keymap::{apply_keymap, canon_keystroke, KeyAction, Keymap, keymap, pretty_keystroke};
use crate::macos::{discover_script_actions, ensure_scripts_dir};
use crate::model::{path_label, RENAME_ERR_COLOR};
use crate::i18n::Language;
use crate::prefs::{apply_prefs, palette_alpha, Prefs, PrefsGlobal, prefs};
use crate::sftp::{apply_sftp_servers, keychain_delete_password, sftp_servers, SftpServer};
use crate::theme::{
    apply_icon_bg, apply_icon_pack, apply_menu_style, apply_theme, icon_bg, icon_pack, IconBg,
    menu_style, MenuStyle, palette_colors, PRESETS, preview_icon_render, Theme, theme,
};
use crate::ui_widgets::static_scrollbar_thumb;

/// Which theme color a hex field edits.
#[derive(Clone, Copy, PartialEq)]
enum ColorTarget {
    Bg,
    Text,
    Hover,
    MenuBg,
    MenuText,
}

/// The Settings window: a tabbed customization surface.
pub(crate) struct Settings {
    tab: usize,
    /// The section within the active tab the rail last jumped to (highlighted
    /// in the nested sidebar list).
    section: usize,
    /// Scrolls the content pane so a rail sub-item can jump to its section.
    content_scroll: ScrollHandle,
    pub(crate) focus: FocusHandle,
    /// The action whose keystroke is currently being recorded, if any.
    recording: Option<KeyAction>,
    /// In-progress hex color entry: (which color, typed hex digits).
    color_edit: Option<(ColorTarget, String)>,
    /// In-progress typed entry for the search-window opacity (the digits shown
    /// while the value field is focused). `None` when not editing.
    opacity_edit: Option<String>,
    /// Why making Folio the default folder app failed (shown under its toggle).
    folder_app_error: Option<String>,
}

thread_local! {
    static SETTINGS_WINDOW: RefCell<Option<gpui::WindowHandle<Settings>>> = const { RefCell::new(None) };
}

/// Section names shown as nested rail items for a settings tab (and the order
/// they appear in the content pane, after the page header at child index 0).
fn tab_sections(tab: usize) -> Vec<&'static str> {
    match tab {
        0 => vec![
            i18n::s().explorer,
            i18n::s().inspector,
            i18n::s().command_palette,
            i18n::s().sidebar,
            i18n::s().connections,
            i18n::s().script_actions,
            i18n::s().software_update,
            i18n::s().developer,
        ],
        2 => vec![i18n::s().theme, i18n::s().colors, i18n::s().menu, i18n::s().app_icon, i18n::s().icon_pack],
        _ => vec![],
    }
}

impl Settings {
    pub(crate) fn new(cx: &mut Context<Self>) -> Self {
        // Repaint when the shared update-check state changes (the check runs
        // async; the main window may also drive it).
        cx.observe_global::<PrefsGlobal>(|_, cx| cx.notify()).detach();
        cx.observe_global::<UpdateCheckGlobal>(|_, cx| cx.notify()).detach();
        Settings {
            tab: 0,
            section: 0,
            content_scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            recording: None,
            color_edit: None,
            opacity_edit: None,
            folder_app_error: None,
        }
    }

    /// Kick off a GitHub check from the Settings "Updates" row.
    fn start_update_check(&self, cx: &mut Context<Self>) {
        cx.set_global(UpdateCheckGlobal(UpdateCheck::Checking));
        cx.spawn(async move |_, cx| {
            let tag = cx.background_spawn(async move { fetch_latest_tag() }).await;
            let next = match tag {
                None => UpdateCheck::Failed,
                Some(tag) => {
                    if parse_version(&tag) > parse_version(env!("CARGO_PKG_VERSION")) {
                        UpdateCheck::Available(tag)
                    } else {
                        UpdateCheck::UpToDate
                    }
                }
            };
            let _ = cx.update(|cx| cx.set_global(UpdateCheckGlobal(next)));
        })
        .detach();
    }

    /// Route key events: opacity/hex entry first, then keybind recording.
    fn handle_settings_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        if self.opacity_edit.is_some() {
            self.handle_opacity_key(ev, cx);
        } else if self.color_edit.is_some() {
            self.handle_hex_key(ev, cx);
        } else if self.recording.is_some() {
            self.handle_keybind_key(ev, cx);
        } else {
            return;
        }
        // Embedded as a tab, the browser's key handler sits above us —
        // keys typed into a Settings field mustn't also act there.
        cx.stop_propagation();
    }

    /// Capture typed digits for the search-window opacity field; each edit
    /// applies live (clamped 40–100), Enter/Esc finish. Typing "30" sets 30%.
    fn handle_opacity_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let apply = |s: &str, cx: &mut Context<Self>| {
            if let Ok(n) = s.parse::<u8>() {
                let mut np = prefs();
                np.palette_opacity = n.clamp(20, 100);
                apply_prefs(np, cx);
            }
        };
        match ev.keystroke.key.as_str() {
            "escape" | "enter" | "tab" => {
                // Commit whatever's typed (clamped), then leave edit mode.
                if let Some(s) = self.opacity_edit.take() {
                    if !s.is_empty() {
                        apply(&s, cx);
                    }
                }
                cx.notify();
            }
            "backspace" => {
                if let Some(s) = self.opacity_edit.as_mut() {
                    s.pop();
                }
                if let Some(s) = self.opacity_edit.clone() {
                    if !s.is_empty() {
                        apply(&s, cx);
                    }
                }
                cx.notify();
            }
            _ => {
                if let Some(ch) = ev.keystroke.key_char.as_ref() {
                    if let Some(s) = self.opacity_edit.as_mut() {
                        for c in ch.chars() {
                            // Up to 3 digits ("100"); ignore anything else.
                            if c.is_ascii_digit() && s.len() < 3 {
                                s.push(c);
                            }
                        }
                    }
                    // Apply live as they type so the preview updates.
                    if let Some(s) = self.opacity_edit.clone() {
                        if !s.is_empty() {
                            apply(&s, cx);
                        }
                    }
                    cx.notify();
                }
            }
        }
    }

    /// Capture typed hex digits for a color field; Enter applies, Esc cancels.
    fn handle_hex_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let Some((target, _)) = self.color_edit.clone() else {
            return;
        };
        match ev.keystroke.key.as_str() {
            "escape" => {
                self.color_edit = None;
                cx.notify();
            }
            "backspace" => {
                if let Some((_, s)) = self.color_edit.as_mut() {
                    s.pop();
                }
                cx.notify();
            }
            "enter" => {
                if let Some((_, s)) = &self.color_edit {
                    if let Ok(c) = u32::from_str_radix(s, 16) {
                        match target {
                            ColorTarget::Bg => {
                                let mut nt = theme();
                                nt.bg = c;
                                apply_theme(nt, cx);
                            }
                            ColorTarget::Text => {
                                let mut nt = theme();
                                nt.text = c;
                                apply_theme(nt, cx);
                            }
                            ColorTarget::Hover => {
                                let mut nt = theme();
                                nt.hover = c;
                                apply_theme(nt, cx);
                            }
                            ColorTarget::MenuBg => {
                                let mut nm = menu_style();
                                nm.bg = c;
                                nm.custom = true;
                                apply_menu_style(nm, cx);
                            }
                            ColorTarget::MenuText => {
                                let mut nm = menu_style();
                                nm.text = c;
                                nm.custom = true;
                                apply_menu_style(nm, cx);
                            }
                        }
                    }
                }
                self.color_edit = None;
                cx.notify();
            }
            _ => {
                if let Some(ch) = ev.keystroke.key_char.as_ref() {
                    // Accept up to 6 hex digits.
                    if let Some((_, s)) = self.color_edit.as_mut() {
                        for c in ch.chars() {
                            if c.is_ascii_hexdigit() && s.len() < 6 {
                                s.push(c.to_ascii_lowercase());
                            }
                        }
                    }
                    cx.notify();
                }
            }
        }
    }

    /// Capture the next keystroke for the action being rebound.
    fn handle_keybind_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let Some(action) = self.recording else {
            return;
        };
        let ks = &ev.keystroke;
        let key = ks.key.as_str();
        let m = &ks.modifiers;
        let bare = !(m.platform || m.control || m.alt || m.shift || m.function);
        match key {
            "escape" if bare => {}
            // A bare ⌫ clears; with modifiers (⇧⌫, ⌥⌘⌫…) it is recorded.
            "backspace" if bare => {
                let mut km = keymap();
                km.set(action, None);
                apply_keymap(km, cx);
            }
            // Ignore lone modifier presses; wait for a real key.
            "cmd" | "ctrl" | "alt" | "shift" | "function" => return,
            _ => {
                let mut km = keymap();
                km.set(action, Some(canon_keystroke(ks)));
                apply_keymap(km, cx);
            }
        }
        self.recording = None;
        cx.notify();
    }
}

impl Render for Settings {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme();
        let tabs = [(i18n::s().general, "\u{2699}"), (i18n::s().keybinds, "\u{2318}"), (i18n::s().customization, "\u{25d0}")];

        // Left tab rail.
        let mut tab_items: Vec<AnyElement> = Vec::new();
        for (i, (name, glyph)) in tabs.iter().enumerate() {
            let active = i == self.tab;
            tab_items.push(
                div()
                    .id(("tab", i))
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .mx_2()
                    .rounded_md()
                    .cursor_pointer()
                    .text_color(if active { rgb(t.text) } else { rgb(t.text_muted) })
                    .when(active, |s| s.bg(rgb(t.surface)))
                    .when(!active, |s| s.hover(|s| s.bg(rgb(t.hover))))
                    .child(
                        div()
                            .w(px(16.0))
                            .flex()
                            .justify_center()
                            .text_color(if active { rgb(t.accent) } else { rgb(t.text_dim) })
                            .child(glyph.to_string()),
                    )
                    .child(name.to_string())
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.tab = i;
                        this.section = 0;
                        this.content_scroll.set_offset(point(px(0.0), px(0.0)));
                        cx.notify();
                    }))
                    .into_any_element(),
            );

            // Nested section links under the active tab — click to jump.
            if i == self.tab {
                for (si, sname) in tab_sections(i).iter().enumerate() {
                    let active_sec = si == self.section;
                    tab_items.push(
                        div()
                            .id(("sec", i * 100 + si))
                            .flex()
                            .items_center()
                            .py_1()
                            .mx_2()
                            .pl(px(34.0))
                            .pr_2()
                            .rounded_md()
                            .cursor_pointer()
                            .text_xs()
                            .text_color(if active_sec { rgb(t.text) } else { rgb(t.text_muted) })
                            .when(active_sec, |s| s.bg(rgb(t.hover)))
                            .when(!active_sec, |s| s.hover(|s| s.bg(rgb(t.hover))))
                            .child(sname.to_string())
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.section = si;
                                this.content_scroll.scroll_to_top_of_item(si + 1);
                                cx.notify();
                            }))
                            .into_any_element(),
                    );
                }
            }
        }

        let rail = div()
            .flex_none()
            .w(px(184.0))
            .h_full()
            .pt_3()
            .flex()
            .flex_col()
            .gap_1()
            .bg(rgb(t.sidebar))
            .border_r_1()
            .border_color(rgb(t.border))
            .child(
                div()
                    .px_4()
                    .pb_2()
                    .text_base()
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(t.text))
                    .child(i18n::s().settings),
            )
            .children(tab_items);

        let children = match self.tab {
            0 => self.render_general(cx),
            1 => self.render_keybinds(cx),
            _ => self.render_customization(cx),
        };

        div()
            .flex()
            .size_full()
            .bg(rgb(t.bg))
            .text_sm()
            .text_color(rgb(t.text))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                this.handle_settings_key(ev, cx);
            }))
            .child(rail)
            .child(
                // Relative wrapper so the scrollbar thumb can overlay the
                // scrolling content at the right edge.
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        // The section blocks are direct children so a rail link
                        // can scroll_to_top_of_item(section_index + 1) to jump.
                        div()
                            .id("settings-content")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.content_scroll)
                            .flex()
                            .flex_col()
                            .gap_4()
                            .p_5()
                            .children(children),
                    )
                    .children(static_scrollbar_thumb(&self.content_scroll)),
            )
    }
}

impl Settings {
    /// The search-window-opacity row: title/description on the left, and on the
    /// right a −/+ stepper around a **typable** value. Click the number to edit
    /// it and just type (e.g. "30" → 30%); Enter/Esc/click-away commit.
    fn render_opacity_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = theme();
        let pct = prefs().palette_opacity;
        let editing = self.opacity_edit.clone();

        let step_btn = |bid: &'static str, glyph: &'static str, delta: i16| {
            div()
                .id(bid)
                .flex_none()
                .w(px(24.0))
                .h(px(24.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .cursor_pointer()
                .bg(rgb(t.surface))
                .text_color(rgb(t.text))
                .hover(|s| s.bg(rgb(t.hover)))
                .child(glyph)
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    // Stepping also leaves the typing field, committing nothing extra.
                    this.opacity_edit = None;
                    let mut np = prefs();
                    let next = (np.palette_opacity as i16 + delta).clamp(20, 100);
                    np.palette_opacity = next as u8;
                    apply_prefs(np, cx);
                    cx.notify();
                }))
        };

        // The value: an editable field when focused, else a clickable label.
        let value: AnyElement = match &editing {
            Some(s) => div()
                .id("opacity-value")
                .flex_none()
                .min_w(px(52.0))
                .px_2()
                .h(px(24.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .bg(rgb(t.bg))
                .border_1()
                .border_color(rgb(t.accent))
                .text_color(rgb(t.text))
                .child(s.clone())
                // A caret so it reads as an active text field.
                .child(div().w(px(1.5)).h(px(13.0)).ml(px(1.0)).bg(rgb(t.text)))
                .child("%")
                .into_any_element(),
            None => div()
                .id("opacity-value")
                .flex_none()
                .min_w(px(52.0))
                .px_2()
                .h(px(24.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .cursor_text()
                .text_color(rgb(t.text))
                .hover(|s| s.bg(rgb(t.hover)))
                .child(format!("{pct}%"))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    // Start empty so the user can just type the number they want.
                    this.opacity_edit = Some(String::new());
                    window.focus(&this.focus);
                    cx.notify();
                }))
                .into_any_element(),
        };

        div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_color(rgb(t.text)).child(i18n::s().search_window_opacity))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(t.text_muted))
                            .child(i18n::s().search_opacity_desc),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(step_btn("opacity-dec", "\u{2212}", -1))
                    .child(value)
                    .child(step_btn("opacity-inc", "+", 1)),
            )
            .into_any_element()
    }

    fn render_language_row(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme();
        let strings = i18n::s();
        let active_language = prefs().language;
        let choices = [
            (Language::System, strings.language_system),
            (Language::En, strings.language_en),
            (Language::ZhCn, strings.language_zh_cn),
        ];
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .child(strings.language)
            .child(
                div()
                    .flex()
                    .gap_1()
                    .p_1()
                    .rounded_md()
                    .bg(rgb(t.surface))
                    .children(choices.into_iter().map(|(language, label)| {
                        div()
                            .id(SharedString::from(format!("language-{}", language.key())))
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .when(language == active_language, |d| d.bg(rgb(t.selected)))
                            .hover(|d| d.bg(rgb(t.hover)))
                            .child(label)
                            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                                let mut next = prefs();
                                if next.language != language {
                                    next.language = language;
                                    apply_prefs(next, cx);
                                }
                            }))
                    })),
            )
    }

    /// The General tab as an ordered list of blocks: page header, then one card
    /// per section (matching `tab_sections(0)`), then the reset button. Returned
    /// as separate children so the rail can scroll to any section.
    fn render_general(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let p = prefs();
        let t = theme();
        let script_count = discover_script_actions().len();

        let scripts_folder_row = div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_color(rgb(t.text)).child(i18n::s().scripts_folder))
                    .child(div().text_xs().text_color(rgb(t.text_muted)).child(i18n::fmt_scripts_loaded(script_count))),
            )
            .child(
                div()
                    .id("open-scripts")
                    .flex_none()
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(rgb(t.surface))
                    .text_color(rgb(t.text))
                    .hover(|s| s.bg(rgb(t.hover)))
                    .active(|s| s.bg(rgb(t.selected)))
                    .child(i18n::s().open_scripts_folder)
                    .on_click(cx.listener(|_, _: &ClickEvent, _, _| {
                        if let Some(dir) = ensure_scripts_dir() {
                            let _ = Command::new("open").arg(&dir).spawn();
                        }
                    })),
            )
            .into_any_element();

        // Connections (SFTP) section rows: the auth-mode choice, then the saved
        // servers with a Remove button each, then how to add more.
        let mut connection_rows: Vec<AnyElement> = Vec::new();
        connection_rows.push(
            toggle_row(
                "tg-ssh-system",
                i18n::s().use_ssh_config,
                i18n::s().ssh_config_desc,
                p.ssh_use_system,
                cx.listener(|_, _: &ClickEvent, _, cx| {
                    let mut np = prefs();
                    np.ssh_use_system = !np.ssh_use_system;
                    np.ssh_configured = true;
                    apply_prefs(np, cx);
                    cx.notify();
                }),
            )
            .into_any_element(),
        );
        let servers = sftp_servers();
        if servers.is_empty() {
            connection_rows.push(
                div()
                    .text_xs()
                    .text_color(rgb(t.text_dim))
                    .child(
                        i18n::s().no_saved_servers,
                    )
                    .into_any_element(),
            );
        } else {
            for (i, s) in servers.iter().enumerate() {
                let srv = s.clone();
                connection_rows.push(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_4()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(div().text_color(rgb(t.text)).child(s.name.clone()))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(t.text_muted))
                                        .child(format!("sftp://{}", s.display())),
                                ),
                        )
                        .child(
                            div()
                                .id(("sftp-remove", i))
                                .flex_none()
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .cursor_pointer()
                                .bg(rgb(t.hover))
                                .text_color(rgb(t.text))
                                .hover(|s| s.border_color(rgb(0xd9544f)).text_color(rgb(0xd9544f)))
                                .border_1()
                                .border_color(rgb(t.border))
                                .child(i18n::s().remove)
                                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                                    if srv.use_password {
                                        keychain_delete_password(&srv);
                                    }
                                    let list: Vec<SftpServer> = sftp_servers()
                                        .into_iter()
                                        .filter(|x| x.display() != srv.display())
                                        .collect();
                                    apply_sftp_servers(list, cx);
                                    cx.notify();
                                })),
                        )
                        .into_any_element(),
                );
            }
        }

        vec![
            settings_header(
                i18n::s().general,
                i18n::s().general_desc,
            )
            .into_any_element(),
            settings_section(
                i18n::s().explorer,
                Some(i18n::s().explorer_desc),
                vec![
                    self.render_language_row(cx).into_any_element(),
                    toggle_row(
                        "tg-settings-tab",
                        i18n::s().settings_in_tab,
                        i18n::s().settings_in_tab_desc,
                        p.settings_in_tab,
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut np = prefs();
                            np.settings_in_tab = !np.settings_in_tab;
                            apply_prefs(np, cx);
                            cx.notify();
                        }),
                    )
                    .into_any_element(),
                    toggle_row(
                        "tg-show-parent",
                        i18n::s().show_parent,
                        i18n::s().show_parent_desc,
                        p.show_parent,
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut np = prefs();
                            np.show_parent = !np.show_parent;
                            apply_prefs(np, cx);
                            cx.notify();
                        }),
                    )
                    .into_any_element(),
                    toggle_row(
                        "tg-show-hidden",
                        i18n::s().show_hidden_files,
                        i18n::s().show_hidden_files_desc,
                        p.show_hidden,
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut np = prefs();
                            np.show_hidden = !np.show_hidden;
                            apply_prefs(np, cx);
                            cx.notify();
                        }),
                    )
                    .into_any_element(),
                    toggle_row(
                        "tg-folders-first",
                        i18n::s().folders_first,
                        i18n::s().folders_first_desc,
                        p.folders_first,
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut np = prefs();
                            np.folders_first = !np.folders_first;
                            apply_prefs(np, cx);
                            cx.notify();
                        }),
                    )
                    .into_any_element(),
                    toggle_row(
                        "tg-double-click-folders",
                        i18n::s().double_click_folders,
                        i18n::s().double_click_folders_desc,
                        p.double_click_folders,
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut np = prefs();
                            np.double_click_folders = !np.double_click_folders;
                            apply_prefs(np, cx);
                            cx.notify();
                        }),
                    )
                    .into_any_element(),
                    toggle_row(
                        "tg-enter-opens",
                        i18n::s().return_opens,
                        i18n::s().return_opens_desc,
                        p.enter_opens,
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut np = prefs();
                            np.enter_opens = !np.enter_opens;
                            apply_prefs(np, cx);
                            cx.notify();
                        }),
                    )
                    .into_any_element(),
                    toggle_row(
                        "tg-default-folder-app",
                        i18n::s().open_folders_in_folio,
                        &match &self.folder_app_error {
                            None => i18n::s().open_folders_in_folio_desc.to_string(),
                            Some(e) => i18n::fmt_folder_app_error(e),
                        },
                        default_folder_app_cached(),
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            let want = !default_folder_app_cached();
                            match set_default_folder_app(want) {
                                Ok(()) => {
                                    this.folder_app_error = None;
                                    DEFAULT_FOLDER_APP.store(is_default_folder_app(), Ordering::Relaxed);
                                }
                                Err(e) => this.folder_app_error = Some(e),
                            }
                            cx.notify();
                        }),
                    )
                    .into_any_element(),

                    toggle_row(
                        "tg-filter-button",
                        i18n::s().filter_button,
                        i18n::s().filter_button_desc,
                        p.show_filter_button,
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut np = prefs();
                            np.show_filter_button = !np.show_filter_button;
                            apply_prefs(np, cx);
                            cx.notify();
                        }),
                    )
                    .into_any_element(),
                    toggle_row(
                        "tg-terminal",
                        i18n::s().terminal_mode,
                        i18n::s().terminal_mode_desc,
                        p.terminal,
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut np = prefs();
                            np.terminal = !np.terminal;
                            apply_prefs(np, cx);
                            cx.notify();
                        }),
                    )
                    .into_any_element(),
                    toggle_row(
                        "tg-term-history",
                        i18n::s().terminal_history,
                        i18n::s().terminal_history_desc,
                        p.term_history,
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut np = prefs();
                            np.term_history = !np.term_history;
                            apply_prefs(np, cx);
                            cx.notify();
                        }),
                    )
                    .into_any_element(),
                ],
            ),
            settings_section(
                i18n::s().inspector,
                Some(i18n::s().inspector_desc),
                vec![
                    toggle_row(
                        "tg-preview",
                        i18n::s().preview,
                        i18n::s().preview_desc,
                        p.preview,
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut np = prefs();
                            np.preview = !np.preview;
                            apply_prefs(np, cx);
                            cx.notify();
                        }),
                    )
                    .into_any_element(),
                    toggle_row(
                        "tg-preview-pages",
                        i18n::s().preview_page_controls,
                        i18n::s().preview_page_controls_desc,
                        p.preview_pages,
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut np = prefs();
                            np.preview_pages = !np.preview_pages;
                            apply_prefs(np, cx);
                            cx.notify();
                        }),
                    )
                    .into_any_element(),
                    toggle_row(
                        "tg-info",
                        i18n::s().information,
                        i18n::s().information_desc,
                        p.info,
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut np = prefs();
                            np.info = !np.info;
                            apply_prefs(np, cx);
                            cx.notify();
                        }),
                    )
                    .into_any_element(),
                ],
            ),
            settings_section(
                i18n::s().command_palette,
                Some(i18n::s().command_palette_desc),
                vec![
                    toggle_row(
                        "tg-palette-history",
                        i18n::s().palette_history,
                        i18n::s().palette_history_desc,
                        p.palette_history,
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut np = prefs();
                            np.palette_history = !np.palette_history;
                            apply_prefs(np, cx);
                            cx.notify();
                        }),
                    )
                    .into_any_element(),
                    self.render_opacity_row(cx),
                    // Live sample so the opacity change is visible immediately.
                    palette_opacity_preview(),
                ],
            ),
            settings_section(
                i18n::s().sidebar,
                None,
                vec![
                    toggle_row(
                        "tg-groups",
                        i18n::s().sidebar_groups,
                        i18n::s().sidebar_groups_desc,
                        p.groups_enabled,
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut np = prefs();
                            np.groups_enabled = !np.groups_enabled;
                            apply_prefs(np, cx);
                            cx.notify();
                        }),
                    )
                    .into_any_element(),
                    toggle_row(
                        "tg-waterfall",
                        i18n::s().waterfall_tree,
                        i18n::s().waterfall_tree_desc,
                        p.waterfall,
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut np = prefs();
                            np.waterfall = !np.waterfall;
                            apply_prefs(np, cx);
                            cx.notify();
                        }),
                    )
                    .into_any_element(),
                    stepper_row(
                        "st-recents",
                        i18n::s().recent_folders,
                        i18n::s().recent_folders_desc,
                        if p.recent_limit == 0 {
                            i18n::s().off.to_string()
                        } else {
                            p.recent_limit.to_string()
                        },
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut np = prefs();
                            np.recent_limit = np.recent_limit.saturating_sub(1);
                            apply_prefs(np, cx);
                            cx.notify();
                        }),
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut np = prefs();
                            np.recent_limit = (np.recent_limit + 1).min(RECENTS_CAP);
                            apply_prefs(np, cx);
                            cx.notify();
                        }),
                    )
                    .into_any_element(),
                ],
            ),
            settings_section(
                i18n::s().connections,
                Some(i18n::s().connections_desc),
                connection_rows,
            ),
            settings_section(
                i18n::s().script_actions,
                Some(i18n::s().script_actions_desc),
                vec![
                    toggle_row(
                        "tg-script-actions",
                        i18n::s().run_script_actions,
                        i18n::s().run_script_actions_desc,
                        p.script_actions,
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut np = prefs();
                            np.script_actions = !np.script_actions;
                            if np.script_actions {
                                ensure_scripts_dir();
                            }
                            apply_prefs(np, cx);
                            cx.notify();
                        }),
                    )
                    .into_any_element(),
                    scripts_folder_row,
                ],
            ),
            settings_section(
                i18n::s().software_update,
                None,
                vec![self.render_update_row(cx)],
            ),
            settings_section(
                i18n::s().developer,
                Some(i18n::s().developer_desc),
                vec![toggle_row(
                    "tg-show-fps",
                    i18n::s().fps_meter,
                    i18n::s().fps_meter_desc,
                    p.show_fps,
                    cx.listener(|_, _: &ClickEvent, _, cx| {
                        let mut np = prefs();
                        np.show_fps = !np.show_fps;
                        apply_prefs(np, cx);
                        cx.notify();
                    }),
                )
                .into_any_element()],
            ),
            div()
                .pt_1()
                .child(reset_button(
                    "reset-general",
                    i18n::s().reset_general,
                    cx.listener(|_, _: &ClickEvent, _, cx| {
                        apply_prefs(Prefs::default(), cx);
                        cx.notify();
                    }),
                ))
                .into_any_element(),
        ]
    }

    /// The Software-Update row: current version plus a Check / Install &
    /// Relaunch button, driven by the shared UpdateCheck state.
    fn render_update_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = theme();
        let state = cx.global::<UpdateCheckGlobal>().0.clone();
        let status: Option<String> = match &state {
            UpdateCheck::Idle => None,
            UpdateCheck::Checking => Some(i18n::s().checking.into()),
            UpdateCheck::UpToDate => Some(i18n::s().up_to_date.into()),
            UpdateCheck::Available(v) => Some(i18n::fmt_release_available(v)),
            UpdateCheck::Failed => Some(i18n::s().github_unreachable.into()),
            UpdateCheck::Install(v) => Some(i18n::fmt_installing_update(v)),
        };
        let button: Option<&'static str> = match &state {
            UpdateCheck::Idle => Some(i18n::s().check_for_updates),
            UpdateCheck::UpToDate => Some(i18n::s().check_again),
            UpdateCheck::Failed => Some(i18n::s().try_again),
            UpdateCheck::Available(_) => Some(i18n::s().install_and_relaunch),
            UpdateCheck::Checking | UpdateCheck::Install(_) => None,
        };
        let avail = matches!(state, UpdateCheck::Available(_));
        let avail_tag = match &state {
            UpdateCheck::Available(v) => Some(v.clone()),
            _ => None,
        };
        let mut right = div().flex_none().flex().items_center().gap_2();
        if let Some(s) = status {
            right = right.child(
                div()
                    .text_xs()
                    .text_color(rgb(if avail { t.accent } else { t.text_muted }))
                    .child(s),
            );
        }
        if let Some(label) = button {
            right = right.child(
                div()
                    .id("update-check-btn")
                    .flex_none()
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(if avail { rgb(t.accent) } else { rgb(t.surface) })
                    .text_color(if avail { rgb(0xffffff) } else { rgb(t.text) })
                    .hover(|s| s.bg(rgb(t.hover)))
                    .active(|s| s.bg(rgb(t.selected)))
                    .child(label)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        if let Some(v) = avail_tag.clone() {
                            cx.set_global(UpdateCheckGlobal(UpdateCheck::Install(v)));
                        } else {
                            this.start_update_check(cx);
                        }
                        cx.notify();
                    })),
            );
        }
        div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_color(rgb(t.text))
                            .child(i18n::fmt_version(
                                env!("CARGO_PKG_VERSION"),
                                // Build stamp (git short SHA) baked in at compile
                                // time so "which build am I actually running?"
                                // is answerable from Settings. "dev" when built
                                // without the stamp.
                                option_env!("FOLIO_BUILD_SHA").unwrap_or("dev"),
                            )),
                    )
                    .child(div().text_xs().text_color(rgb(t.text_muted)).child(
                        i18n::s().update_desc,
                    )),
            )
            .child(right)
            .into_any_element()
    }

    fn render_keybinds(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let t = theme();
        let km = keymap();
        let mut rows = [Vec::new(), Vec::new()];
        let mut clashing = 0usize;
        for action in KeyAction::ALL.iter().copied() {
            let recording = self.recording == Some(action);
            let binding = km.get(action);
            let (others, fixed) = km.conflicts(action);
            let conflict = !recording && (!others.is_empty() || fixed.is_some());
            clashing += usize::from(conflict);
            let note = conflict.then(|| {
                let mut names: Vec<String> = others.iter().map(|o| o.label().to_string()).collect();
                names.extend(fixed.map(|f| i18n::fmt_builtin_shortcut(f)));
                i18n::fmt_shortcut_conflict(&names)
            });
            // The binding chip: shows the keystroke, "Unbound", or a recording hint.
            let (chip_text, chip_dim) = if recording {
                (i18n::s().record_keys.to_string(), false)
            } else {
                match binding {
                    Some(b) => (pretty_keystroke(b), false),
                    None => (i18n::s().unbound.to_string(), true),
                }
            };
            rows[usize::from(action.is_palette())].push(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .py_1()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(div().text_color(rgb(t.text)).child(action.label()))
                            .children(action.builtin_hint().map(|h| div().text_xs().text_color(rgb(t.text_dim)).child(h)))
                            .children(note.map(|n| div().text_xs().text_color(rgb(RENAME_ERR_COLOR)).child(n))),
                    )
                    .child(
                        div()
                            .id(("kb", action.id()))
                            .flex_none()
                            .min_w(px(150.0))
                            .px_2()
                            .py(px(2.0))
                            .rounded_md()
                            .cursor_pointer()
                            .text_xs()
                            .bg(rgb(t.surface))
                            .border_1()
                            .border_color(if recording {
                                rgb(t.accent)
                            } else if conflict {
                                rgb(RENAME_ERR_COLOR)
                            } else {
                                rgb(t.border)
                            })
                            .text_color(if chip_dim { rgb(t.text_dim) } else { rgb(t.text) })
                            .hover(|s| s.border_color(rgb(t.accent)))
                            .child(chip_text)
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                this.recording = Some(action);
                                window.focus(&this.focus);
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
            );
        }
        let [general, palette] = rows;
        vec![
            settings_header(
                i18n::s().keybinds,
                i18n::s().keybinds_desc,
            )
            .into_any_element(),
            if clashing > 0 {
                div()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(RENAME_ERR_COLOR))
                    .text_xs()
                    .text_color(rgb(RENAME_ERR_COLOR))
                    .child(i18n::fmt_shortcut_conflict_count(clashing))
                    .into_any_element()
            } else {
                div().into_any_element()
            },
            settings_section(KeyAction::NewTab.category_label(), None, general),
            settings_section(KeyAction::PaletteCursorStart.category_label(), None, palette),
            div()
                .pt_1()
                .child(reset_button(
                    "reset-keybinds",
                    i18n::s().reset_keybinds,
                    cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.recording = None;
                        apply_keymap(Keymap::defaults(), cx);
                        cx.notify();
                    }),
                ))
                .into_any_element(),
        ]
    }

    fn render_customization(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let t = theme();

        // Preset palette cards.
        let mut presets: Vec<AnyElement> = Vec::new();
        for (i, (name, preset)) in PRESETS.iter().enumerate() {
            let preset = *preset;
            let selected = preset == t;
            presets.push(
                div()
                    .id(("preset", i))
                    .w(px(150.0))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded_lg()
                    .cursor_pointer()
                    .border_1()
                    .border_color(if selected { rgb(t.accent) } else { rgb(t.border) })
                    .bg(rgb(preset.bg))
                    .hover(|s| s.border_color(rgb(t.accent)))
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .child(swatch_dot(preset.sidebar))
                            .child(swatch_dot(preset.surface))
                            .child(swatch_dot(preset.accent))
                            .child(swatch_dot(preset.text)),
                    )
                    .child(div().text_color(rgb(preset.text)).child(name.to_string()))
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        apply_theme(preset, cx);
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }
        let presets_grid = div()
            .flex()
            .flex_wrap()
            .gap_3()
            .children(presets)
            .into_any_element();

        // A color control: name + description on the left, hex field on the
        // right, and the swatch spectrum below.
        let color_block = |title: &str,
                           desc: &str,
                           target: ColorTarget,
                           current: u32,
                           spectrum: AnyElement,
                           hex: AnyElement| {
            let t = theme();
            let _ = (target, current);
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_4()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(div().text_color(rgb(t.text)).child(title.to_string()))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(t.text_muted))
                                        .child(desc.to_string()),
                                ),
                        )
                        .child(hex),
                )
                .child(spectrum)
                .into_any_element()
        };

        // Menu preview + caption.
        let menu_preview_row = div()
            .flex()
            .items_center()
            .gap_4()
            .child(self.menu_preview())
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(t.text_muted))
                    .child(i18n::s().menu_preview),
            )
            .into_any_element();

        // App-icon preview + upload/reset controls.
        let app_icon_row = div()
            .flex()
            .items_center()
            .gap_4()
            .child(self.app_icon_preview())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(t.text_muted))
                            .child(i18n::s().icon_bg_desc),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                div()
                                    .id("icon-bg-upload")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .bg(rgb(t.surface))
                                    .border_1()
                                    .border_color(rgb(t.border))
                                    .hover(|s| s.border_color(rgb(t.accent)))
                                    .child(i18n::s().upload_background)
                                    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                        let rx = cx.prompt_for_paths(PathPromptOptions {
                                            files: true,
                                            directories: false,
                                            multiple: false,
                                            prompt: Some(i18n::s().choose_background_image.into()),
                                        });
                                        cx.spawn(async move |_, cx| {
                                            if let Ok(Ok(Some(paths))) = rx.await {
                                                if let Some(p) = paths.into_iter().next() {
                                                    if let Some(dest) = store_icon_bg_image(&p) {
                                                        let _ = cx.update(|cx| {
                                                            apply_icon_bg(IconBg::Image(dest), cx)
                                                        });
                                                    }
                                                }
                                            }
                                        })
                                        .detach();
                                    })),
                            )
                            .child(
                                div()
                                    .id("icon-bg-reset")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .bg(rgb(t.hover))
                                    .hover(|s| s.bg(rgb(t.selected)))
                                    .child(i18n::s().reset)
                                    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                        apply_icon_bg(IconBg::Default, cx);
                                    })),
                            ),
                    ),
            )
            .into_any_element();

        // Icon-pack status + choose/reset + note.
        let icon_pack_row = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_color(rgb(t.text))
                    .child(match icon_pack() {
                        Some(p) => i18n::fmt_current_icon_pack(&path_label(&p)),
                        None => i18n::s().using_macos_icons.to_string(),
                    }),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        div()
                            .id("pack-choose")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(rgb(t.surface))
                            .border_1()
                            .border_color(rgb(t.border))
                            .hover(|s| s.border_color(rgb(t.accent)))
                            .child(i18n::s().choose_folder)
                            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                let rx = cx.prompt_for_paths(PathPromptOptions {
                                    files: false,
                                    directories: true,
                                    multiple: false,
                                    prompt: Some(i18n::s().choose_icon_pack.into()),
                                });
                                cx.spawn(async move |this, cx| {
                                    if let Ok(Ok(Some(paths))) = rx.await {
                                        if let Some(p) = paths.into_iter().next() {
                                            let _ = this
                                                .update(cx, |_, cx| apply_icon_pack(Some(p), cx));
                                        }
                                    }
                                })
                                .detach();
                            })),
                    )
                    .child(
                        div()
                            .id("pack-reset")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(rgb(t.hover))
                            .hover(|s| s.bg(rgb(t.selected)))
                            .child(i18n::s().use_macos_icons)
                            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                apply_icon_pack(None, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(t.text_dim))
                    .child(
                        i18n::s().icon_pack_format,
                    ),
            )
            .into_any_element();

        vec![
            settings_header(
                i18n::s().customization,
                i18n::s().customization_desc,
            )
            .into_any_element(),
            settings_section(
                i18n::s().theme,
                Some(i18n::s().theme_desc),
                vec![presets_grid],
            ),
            settings_section(
                i18n::s().colors,
                Some(i18n::s().colors_desc),
                vec![
                    color_block(
                        i18n::s().background,
                        i18n::s().background_desc,
                        ColorTarget::Bg,
                        t.bg,
                        self.color_row("bg", t.bg, |t, c| t.bg = c, cx).into_any_element(),
                        self.hex_field(ColorTarget::Bg, t.bg, cx).into_any_element(),
                    ),
                    color_block(
                        i18n::s().text,
                        i18n::s().text_desc,
                        ColorTarget::Text,
                        t.text,
                        self.color_row("text", t.text, |t, c| t.text = c, cx).into_any_element(),
                        self.hex_field(ColorTarget::Text, t.text, cx).into_any_element(),
                    ),
                    color_block(
                        i18n::s().mouseover,
                        i18n::s().mouseover_desc,
                        ColorTarget::Hover,
                        t.hover,
                        self.color_row("hover", t.hover, |t, c| t.hover = c, cx).into_any_element(),
                        self.hex_field(ColorTarget::Hover, t.hover, cx).into_any_element(),
                    ),
                ],
            ),
            settings_section(
                i18n::s().menu,
                Some(i18n::s().menu_desc),
                vec![
                    menu_preview_row,
                    color_block(
                        i18n::s().menu_color,
                        i18n::s().menu_color_desc,
                        ColorTarget::MenuBg,
                        menu_style().bg,
                        self.menu_color_row("menubg", menu_style().bg, |m, c| m.bg = c, cx)
                            .into_any_element(),
                        self.hex_field(ColorTarget::MenuBg, menu_style().bg, cx).into_any_element(),
                    ),
                    color_block(
                        i18n::s().menu_text_color,
                        i18n::s().menu_text_color_desc,
                        ColorTarget::MenuText,
                        menu_style().text,
                        self.menu_color_row("menutext", menu_style().text, |m, c| m.text = c, cx)
                            .into_any_element(),
                        self.hex_field(ColorTarget::MenuText, menu_style().text, cx)
                            .into_any_element(),
                    ),
                    stepper_row(
                        "st-menu-opacity",
                        i18n::s().opacity,
                        i18n::s().menu_opacity_desc,
                        format!("{}%", menu_style().opacity),
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut m = menu_style();
                            m.opacity = m.opacity.saturating_sub(10);
                            apply_menu_style(m, cx);
                            cx.notify();
                        }),
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut m = menu_style();
                            m.opacity = (m.opacity + 10).min(100);
                            apply_menu_style(m, cx);
                            cx.notify();
                        }),
                    )
                    .into_any_element(),
                    stepper_row(
                        "st-menu-size",
                        i18n::s().text_size,
                        i18n::s().menu_text_size_desc,
                        format!("{}{}", menu_style().font_px as i32, i18n::s().unit_pixels),
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut m = menu_style();
                            m.font_px = (m.font_px - 1.0).max(9.0);
                            apply_menu_style(m, cx);
                            cx.notify();
                        }),
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut m = menu_style();
                            m.font_px = (m.font_px + 1.0).min(24.0);
                            apply_menu_style(m, cx);
                            cx.notify();
                        }),
                    )
                    .into_any_element(),
                ],
            ),
            settings_section(
                i18n::s().app_icon,
                Some(i18n::s().app_icon_desc),
                vec![app_icon_row, self.icon_color_row(cx).into_any_element()],
            ),
            settings_section(
                i18n::s().icon_pack,
                Some(i18n::s().icon_pack_desc),
                vec![icon_pack_row],
            ),
            div()
                .pt_1()
                .child(reset_button(
                    "reset-customization",
                    i18n::s().reset_customization,
                    cx.listener(|_, _: &ClickEvent, _, cx| {
                        apply_theme(Theme::default(), cx);
                        apply_menu_style(MenuStyle::default(), cx);
                        apply_icon_bg(IconBg::Default, cx);
                        apply_icon_pack(None, cx);
                        cx.notify();
                    }),
                ))
                .into_any_element(),
        ]
    }

    /// A grid of color swatches; clicking one sets a single theme field via
    /// `set`. `tag` keeps element ids unique across rows that share colors.
    fn color_row(
        &self,
        tag: &'static str,
        current: u32,
        set: fn(&mut Theme, u32),
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = theme();
        let mut swatches: Vec<AnyElement> = Vec::new();
        for c in palette_colors() {
            let selected = c == current;
            swatches.push(
                div()
                    .id((tag, c as usize))
                    .w(px(22.0))
                    .h(px(22.0))
                    .rounded_md()
                    .cursor_pointer()
                    .bg(rgb(c))
                    .border_2()
                    .border_color(if selected { rgb(t.accent) } else { rgb(t.border) })
                    .hover(|s| s.border_color(rgb(t.accent)))
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        let mut nt = theme();
                        set(&mut nt, c);
                        apply_theme(nt, cx);
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }
        div().flex().flex_wrap().gap_1().children(swatches)
    }

    /// Like [`color_row`] but sets a field on the menu style.
    fn menu_color_row(
        &self,
        tag: &'static str,
        current: u32,
        set: fn(&mut MenuStyle, u32),
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = theme();
        let mut swatches: Vec<AnyElement> = Vec::new();
        for c in palette_colors() {
            let selected = c == current;
            swatches.push(
                div()
                    .id((tag, c as usize))
                    .w(px(22.0))
                    .h(px(22.0))
                    .rounded_md()
                    .cursor_pointer()
                    .bg(rgb(c))
                    .border_2()
                    .border_color(if selected { rgb(t.accent) } else { rgb(t.border) })
                    .hover(|s| s.border_color(rgb(t.accent)))
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        let mut nm = menu_style();
                        set(&mut nm, c);
                        nm.custom = true;
                        apply_menu_style(nm, cx);
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }
        div().flex().flex_wrap().gap_1().children(swatches)
    }

    /// A live sample pop-up menu showing the current menu style.
    fn menu_preview(&self) -> impl IntoElement {
        let m = menu_style();
        let t = theme();
        let row = |label: &str| {
            div()
                .mx_1()
                .px_3()
                .py_1()
                .rounded_md()
                .child(label.to_string())
        };
        div()
            .min_w(px(200.0))
            .py_1()
            .bg(m.bg_rgba())
            .text_color(rgb(m.text))
            .text_size(px(m.font_px))
            .rounded_md()
            .border_1()
            .border_color(rgb(t.border_strong))
            .shadow_lg()
            .child(row(i18n::s().open))
            .child(row(i18n::s().rename))
            .child(row(i18n::s().add_to_bookmarks))
            .child(div().my_1().mx_2().h(px(1.0)).bg(rgb(t.border_strong)))
            .child(row(i18n::s().move_to_trash))
    }

    /// A live preview of the app icon (the recolored base — matches the Dock).
    fn app_icon_preview(&self) -> impl IntoElement {
        let mut base = div()
            .flex_none()
            .w(px(80.0))
            .h(px(80.0))
            .flex()
            .items_center()
            .justify_center();
        if let Some(r) = preview_icon_render() {
            base = base.child(img(ImageSource::Render(r)).w(px(80.0)).h(px(80.0)));
        }
        base
    }

    /// Color swatches that set the app-icon background color.
    fn icon_color_row(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme();
        let cur = match icon_bg() {
            IconBg::Color(c) => Some(c),
            _ => None,
        };
        let mut swatches: Vec<AnyElement> = Vec::new();
        for c in palette_colors() {
            let selected = cur == Some(c);
            swatches.push(
                div()
                    .id(("iconbg", c as usize))
                    .w(px(22.0))
                    .h(px(22.0))
                    .rounded_md()
                    .cursor_pointer()
                    .bg(rgb(c))
                    .border_2()
                    .border_color(if selected { rgb(t.accent) } else { rgb(t.border) })
                    .hover(|s| s.border_color(rgb(t.accent)))
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        apply_icon_bg(IconBg::Color(c), cx);
                    }))
                    .into_any_element(),
            );
        }
        div().flex().flex_wrap().gap_1().children(swatches)
    }

    /// A small "current value + editable hex" control for a theme color.
    fn hex_field(
        &self,
        target: ColorTarget,
        current: u32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = theme();
        let editing = self.color_edit.as_ref().filter(|(tt, _)| *tt == target);
        let text = match editing {
            Some((_, s)) => format!("#{s}\u{2502}"),
            None => format!("#{current:06x}"),
        };
        div()
            .id(("hex", target as usize))
            .flex_none()
            .px_2()
            .py(px(2.0))
            .rounded_md()
            .cursor_text()
            .bg(rgb(t.surface))
            .border_1()
            .border_color(if editing.is_some() { rgb(t.accent) } else { rgb(t.border) })
            .text_xs()
            .text_color(rgb(t.text))
            .child(text)
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.color_edit = Some((target, String::new()));
                window.focus(&this.focus);
                cx.notify();
            }))
    }
}

/// A small color dot used in preset previews.
fn swatch_dot(color: u32) -> impl IntoElement {
    div().w(px(14.0)).h(px(14.0)).rounded_full().bg(rgb(color))
}

/// A label/value line in the Information inspector.
pub(crate) fn info_row(label: &str, value: &str) -> impl IntoElement {
    let t = theme();
    div()
        .flex()
        .justify_between()
        .gap_3()
        .text_xs()
        .child(
            div()
                .flex_none()
                .text_color(rgb(t.text_dim))
                .child(label.to_string()),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(rgb(t.text))
                .child(value.to_string()),
        )
}

/// A section heading inside Settings.
pub(crate) fn settings_title(text: &str) -> impl IntoElement {
    div()
        .text_color(rgb(theme().text_muted))
        .text_xs()
        .child(text.to_uppercase())
}

/// The large title + one-line description shown at the top of a settings tab.
fn settings_header(title: &str, subtitle: &str) -> impl IntoElement {
    let t = theme();
    div()
        .flex()
        .flex_col()
        .gap_1()
        .pb_1()
        .child(
            div()
                .text_base()
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(t.text))
                .child(title.to_string()),
        )
        .child(
            div()
                .text_xs()
                .text_color(rgb(t.text_muted))
                .child(subtitle.to_string()),
        )
}

/// A hairline divider used inside settings cards.
fn settings_divider() -> impl IntoElement {
    div().h(px(1.0)).bg(rgb(theme().border))
}

/// A settings "card": a titled, bordered container grouping related rows, each
/// row padded and separated by a hairline. This is the core of the settings
/// look — related controls read as one unit instead of a flat list.
fn settings_section(title: &str, subtitle: Option<&str>, rows: Vec<AnyElement>) -> AnyElement {
    let t = theme();
    let mut header = div()
        .flex()
        .flex_col()
        .gap_1()
        .px_4()
        .pt_3()
        .pb_3()
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(t.text))
                .child(title.to_string()),
        );
    if let Some(s) = subtitle {
        header = header.child(
            div()
                .text_xs()
                .text_color(rgb(t.text_dim))
                .child(s.to_string()),
        );
    }

    let mut card = div()
        .w_full()
        .flex()
        .flex_col()
        .rounded_lg()
        .border_1()
        .border_color(rgb(t.border))
        .bg(Theme::alpha(t.surface, 0x33))
        .child(header)
        .child(settings_divider());

    for (i, row) in rows.into_iter().enumerate() {
        if i > 0 {
            card = card.child(settings_divider());
        }
        card = card.child(div().px_4().py_3().child(row));
    }
    card.into_any_element()
}

/// A "Reset to Default" button (used once per settings tab).
fn reset_button(
    id: &'static str,
    label: &str,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let t = theme();
    div()
        .flex()
        .pt_2()
        .child(
            div()
                .id(id)
                .px_3()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .bg(rgb(t.hover))
                .text_color(rgb(t.text))
                .border_1()
                .border_color(rgb(t.border))
                .hover(|s| s.border_color(rgb(0xd9544f)).text_color(rgb(0xd9544f)))
                .child(label.to_string())
                .on_click(on_click),
        )
}

/// A live sample of the command palette for the opacity setting: a mock
/// explorer backdrop with a scaled-down palette floating over it, using the
/// same background alpha as the real palette. As the opacity stepper changes,
/// this repaints so the user sees exactly how see-through the search window
/// will be over their files.
fn palette_opacity_preview() -> AnyElement {
    let t = theme();
    // Backdrop: a few faux "file rows" (icon chip + name/detail bars) so the
    // transparency is visible — a solid backdrop would hide the effect.
    let faux_row = |icon: u32, w1: f32, w2: f32| {
        div()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .h(px(22.0))
            .child(div().flex_none().w(px(12.0)).h(px(12.0)).rounded_sm().bg(rgb(icon)))
            .child(div().flex_none().w(px(w1)).h(px(7.0)).rounded_full().bg(Theme::alpha(t.text, 0x44)))
            .child(div().flex_none().w(px(w2)).h(px(7.0)).rounded_full().bg(Theme::alpha(t.text, 0x22)))
    };
    // In-flow, fills the fixed-height box (`size_full`). An outer box with only
    // absolutely-positioned children collapses to zero — so the backdrop must be
    // in-flow to reliably paint.
    let backdrop = div()
        .size_full()
        .bg(rgb(t.bg))
        .flex()
        .flex_col()
        .py_2()
        .child(faux_row(t.accent, 90.0, 40.0))
        .child(faux_row(t.accent, 120.0, 30.0))
        .child(faux_row(0xd9844f, 70.0, 55.0))
        .child(faux_row(t.accent, 140.0, 25.0))
        .child(faux_row(0x4faf7a, 60.0, 45.0))
        .child(faux_row(t.accent, 100.0, 35.0))
        .child(faux_row(0xd9544f, 110.0, 30.0));

    // A miniature palette, styled exactly like the real one (same alpha).
    let hint = |k: &'static str| {
        div()
            .px_1()
            .rounded_sm()
            .bg(Theme::alpha(t.text_dim, 0x22))
            .text_color(rgb(t.text_muted))
            .child(k)
    };
    let sample = div()
        .absolute()
        .top(px(14.0))
        .left(px(28.0))
        .right(px(28.0))
        .flex()
        .flex_col()
        .overflow_hidden()
        .bg(Theme::alpha(t.surface, palette_alpha()))
        .rounded_lg()
        .border_1()
        .border_color(rgb(t.border_strong))
        .shadow_lg()
        // Input line.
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
                .child(div().text_color(rgb(t.text)).child(i18n::s().group_documents)),
        )
        // A selected result + a plain one.
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .h(px(24.0))
                .bg(rgb(t.selected))
                .child(div().flex_none().w(px(12.0)).h(px(12.0)).rounded_sm().bg(rgb(t.accent)))
                .child(div().text_color(rgb(t.text)).child(i18n::s().group_documents))
                .child(div().text_xs().text_color(rgb(t.text_muted)).child("~/Documents")),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .h(px(24.0))
                .child(div().flex_none().w(px(12.0)).h(px(12.0)).rounded_sm().bg(rgb(t.accent)))
                .child(div().text_color(rgb(t.text)).child(i18n::s().downloads))
                .child(div().text_xs().text_color(rgb(t.text_muted)).child("~/Downloads")),
        )
        // Footer hints.
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_1()
                .border_t_1()
                .border_color(rgb(t.border_strong))
                .text_xs()
                .text_color(rgb(t.text_dim))
                .child(hint("↩"))
                .child(i18n::s().open)
                .child(hint("esc"))
                .child(i18n::s().close),
        );

    div()
        .relative()
        .w_full()
        .h(px(178.0))
        .rounded_md()
        .overflow_hidden()
        .border_1()
        .border_color(rgb(t.border))
        // Fixed height + in-flow backdrop; the sample palette floats over it.
        .child(backdrop)
        .child(sample)
        .into_any_element()
}

/// A labelled on/off toggle row used in the General settings tab. `id` must be
/// unique per row, or only the first switch receives clicks.
fn toggle_row(
    id: &'static str,
    title: &str,
    desc: &str,
    on: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let t = theme();
    // The pill switch.
    let knob = div()
        .absolute()
        .top(px(2.0))
        .left(if on { px(20.0) } else { px(2.0) })
        .w(px(16.0))
        .h(px(16.0))
        .rounded_full()
        .bg(rgb(0xffffff));
    let switch = div()
        .id(id)
        .flex_none()
        .relative()
        .w(px(38.0))
        .h(px(20.0))
        .rounded_full()
        .cursor_pointer()
        .bg(if on { rgb(t.accent) } else { rgb(t.surface) })
        .child(knob)
        .on_click(on_click);

    div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().text_color(rgb(t.text)).child(title.to_string()))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(t.text_muted))
                        .child(desc.to_string()),
                ),
        )
        .child(switch)
}

/// A settings row with a −/+ stepper and a value label (used for numeric prefs).
fn stepper_row(
    id: &'static str,
    title: &str,
    desc: &str,
    value_label: String,
    on_dec: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_inc: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let t = theme();
    let button = |bid: SharedString, glyph: &str| {
        div()
            .id(bid)
            .flex_none()
            .w(px(24.0))
            .h(px(24.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded_md()
            .cursor_pointer()
            .bg(rgb(t.surface))
            .text_color(rgb(t.text))
            .hover(|s| s.bg(rgb(t.hover)))
            .child(glyph.to_string())
    };

    div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().text_color(rgb(t.text)).child(title.to_string()))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(t.text_muted))
                        .child(desc.to_string()),
                ),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap_2()
                .child(button(SharedString::from(format!("{id}-dec")), "−").on_click(on_dec))
                .child(
                    div()
                        .w(px(40.0))
                        .flex()
                        .justify_center()
                        .text_color(rgb(t.text))
                        .child(value_label),
                )
                .child(button(SharedString::from(format!("{id}-inc")), "+").on_click(on_inc)),
        )
}

/// ⌘, / the palette's Settings: a tab in the main window when that
/// preference is on, else the separate Settings window.
pub(crate) fn open_settings(cx: &mut App) {
    if prefs().settings_in_tab {
        if let Some(view) = MAIN_VIEW.with(|v| v.borrow().as_ref().and_then(|w| w.upgrade())) {
            view.update(cx, |this, cx| this.open_settings_tab(cx));
            cx.activate(true);
            return;
        }
    }
    // The native menu action can arrive while the Settings window is on GPUI's update stack.
    cx.defer(open_settings_window);
}

/// Open the Settings window (shared by the menu action and the palette).
pub(crate) fn open_settings_window(cx: &mut App) {
    let existing = SETTINGS_WINDOW.with(|slot| *slot.borrow());
    if let Some(handle) = existing {
        let updated = handle.update(cx, |view, window, cx| {
            window.activate_window();
            window.focus(&view.focus);
            cx.notify();
        });
        if updated.is_ok() {
            cx.activate(true);
            return;
        }
        SETTINGS_WINDOW.with(|slot| *slot.borrow_mut() = None);
    }

    let bounds = Bounds::centered(None, size(px(760.0), px(560.0)), cx);
    if let Ok(handle) = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some(i18n::s().settings.into()),
                ..Default::default()
            }),
            ..Default::default()
        },
        |window, cx| {
            window.observe_global::<PrefsGlobal>(cx, |window, _| {
                window.set_window_title(i18n::s().settings);
            }).detach();
            let view = cx.new(Settings::new);
            window.focus(&view.read(cx).focus);
            view
        },
    ) {
        SETTINGS_WINDOW.with(|slot| *slot.borrow_mut() = Some(handle));
    }
    cx.activate(true);
}
