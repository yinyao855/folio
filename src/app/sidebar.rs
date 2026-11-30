use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use gpui::{
    anchored, AnyElement, App, ClickEvent, ClipboardItem, Context, div, FontWeight, KeyDownEvent,
    MouseButton, MouseDownEvent, point, prelude::*, px, rgb, rgba, SharedString,
};

use crate::i18n;
use crate::config::{home_dir, save_groups, write_path_list, write_string_list};
use crate::fs_listing::{cached_is_dir, clear_column_cache, read_subdirs};
use crate::macos::{
    cloud_storage_needs_permission, eject_mount, finder_favorites_needs_permission, sidebar_favorites, icon_element, rescan_sidebar_now,
    sidebar_locations,
};
use crate::model::{
    FOLDER_KEY, Group, longest_common_prefix, path_label, resolve_dir, SIDEBAR_COLLAPSED_W,
    SIDEBAR_W, SidebarTarget,
};
use crate::prefs::{apply_prefs, prefs};
use crate::search::list_dir_names;
use crate::sftp::{
    apply_sftp_servers, CredField, keychain_delete_password, keychain_set_password,
    parse_sftp_url, ServerForm, ServerMode, sftp_servers, SftpServer,
};
use crate::theme::{menu_style, Theme, theme};
use crate::ui_widgets::{
    ctx_disabled, ctx_item, ctx_separator, empty_hint, push_bookmark_nav, push_divider,
    push_group_member, push_nav, push_volume_nav, tip,
};
use super::Folio;


fn sidebar_access_row(id: &'static str, label: &'static str, help: &'static str, collapsed: bool) -> AnyElement {
    div().id(id).flex().items_center().mx_1().py_1().rounded_md().cursor_pointer().text_xs()
        .text_color(rgb(theme().text_dim))
        .hover(|s| s.bg(rgb(theme().hover)).text_color(rgb(theme().text)))
        .when(collapsed, |d| d.justify_center().child(i18n::s().sidebar_access_icon))
        .when(!collapsed, |d| d.px_2().child(label))
        .tooltip(tip(help))
        .on_click(|_, _, cx| crate::macos::open_full_disk_access_settings(cx))
        .into_any_element()
}

impl Folio {

    // ----- Connect to Server -----

    fn open_server_dialog(&mut self, cx: &mut Context<Self>) {
        // First run: ask how to authenticate over SSH (a permission-style
        // prompt), then open the connect dialog. Afterwards, go straight in.
        if !prefs().ssh_configured {
            self.ssh_ask = true;
        } else {
            let mut form = ServerForm::default();
            form.mode = if prefs().ssh_use_system {
                ServerMode::Quick
            } else {
                ServerMode::Credentials
            };
            self.server_dialog = Some(form);
        }
        cx.notify();
    }

    /// Answer the first-run SSH prompt, remember the default, and open the
    /// connect dialog on the matching tab.
    fn choose_ssh_mode(&mut self, use_system: bool, cx: &mut Context<Self>) {
        let mut np = prefs();
        np.ssh_use_system = use_system;
        np.ssh_configured = true;
        apply_prefs(np, cx);
        self.ssh_ask = false;
        let mut form = ServerForm::default();
        form.mode = if use_system {
            ServerMode::Quick
        } else {
            ServerMode::Credentials
        };
        self.server_dialog = Some(form);
        cx.notify();
    }

    /// Submit whichever connect tab is active.
    fn submit_server_dialog(&mut self, cx: &mut Context<Self>) {
        let Some(form) = self.server_dialog.clone() else {
            return;
        };
        match form.mode {
            ServerMode::Quick => self.connect_to_server(&form.addr, cx),
            ServerMode::Credentials => self.submit_credentials(cx),
        }
    }

    /// Save an SFTP server from the Credentials tab (password → Keychain) and
    /// connect to it.
    fn submit_credentials(&mut self, cx: &mut Context<Self>) {
        let Some(form) = self.server_dialog.clone() else {
            return;
        };
        let host = form.host.trim().to_string();
        if host.is_empty() {
            return;
        }
        let name = if form.name.trim().is_empty() {
            host.clone()
        } else {
            form.name.trim().to_string()
        };
        let server = SftpServer {
            name,
            host,
            user: form.user.trim().to_string(),
            port: form.port.trim().parse().unwrap_or(0),
            key: String::new(),
            use_password: true,
            auto_reopen: form.auto_reopen,
        };
        // Only overwrite the Keychain when a password was entered (editing an
        // existing server without retyping keeps the stored one).
        if !form.password.is_empty() {
            keychain_set_password(&server, &form.password);
        }
        let mut list = sftp_servers();
        // When editing, drop the original entry (its target may have changed).
        if let Some(old) = &form.editing {
            if *old != server.display() {
                if let Some(prev) = list.iter().find(|s| &s.display() == old).cloned() {
                    keychain_delete_password(&prev);
                }
            }
            list.retain(|s| &s.display() != old);
        }
        if let Some(existing) = list.iter_mut().find(|s| s.display() == server.display()) {
            *existing = server.clone();
        } else {
            list.push(server.clone());
        }
        apply_sftp_servers(list, cx);
        self.server_dialog = None;
        self.connect_sftp(server, cx);
    }

    /// Open the connect dialog pre-filled to edit an existing server.
    pub(super) fn edit_server(&mut self, server: &SftpServer, cx: &mut Context<Self>) {
        self.sidebar_menu = None;
        self.server_dialog = Some(ServerForm::editing_server(server));
        cx.notify();
    }

    /// Hand a server URL off to macOS (`open smb://…`), which shows the native
    /// auth prompt and mounts the share under /Volumes. Records it in history.
    /// `sftp://[user@]host[:port]` instead saves an SFTP server and connects to
    /// it in-app (browsing over SSH, no mount).
    fn connect_to_server(&mut self, raw: &str, cx: &mut Context<Self>) {
        let mut url = raw.trim().to_string();
        if url.is_empty() {
            return;
        }
        // sftp:// / ssh:// → an in-app SFTP server (saved + connected).
        if let Some(rest) = url
            .strip_prefix("sftp://")
            .or_else(|| url.strip_prefix("ssh://"))
        {
            if let Some(mut server) = parse_sftp_url(rest) {
                // Carry the dialog's "reconnect on launch" toggle onto the server.
                server.auto_reopen =
                    self.server_dialog.as_ref().map(|f| f.auto_reopen).unwrap_or(false);
                let mut list = sftp_servers();
                if let Some(existing) = list.iter_mut().find(|s| s.display() == server.display()) {
                    existing.auto_reopen = server.auto_reopen;
                } else {
                    list.push(server.clone());
                }
                apply_sftp_servers(list, cx);
                self.server_dialog = None;
                self.connect_sftp(server, cx);
                return;
            }
        }
        // Default to SMB when no scheme is given.
        if !url.contains("://") {
            url = format!("smb://{url}");
        }
        let _ = Command::new("open").arg(&url).spawn();

        // Most-recent-first, de-duplicated, capped.
        self.server_history.retain(|u| u != &url);
        self.server_history.insert(0, url);
        self.server_history.truncate(10);
        write_string_list("servers.txt", &self.server_history);

        self.server_dialog = None;
        cx.notify();
    }

    pub(super) fn handle_server_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let cmd = ks.modifiers.platform;
        match ks.key.as_str() {
            "escape" => {
                self.server_dialog = None;
                cx.notify();
            }
            "enter" => self.submit_server_dialog(cx),
            "tab" => {
                if let Some(f) = self.server_dialog.as_mut() {
                    if f.mode == ServerMode::Credentials {
                        f.next_field();
                    }
                }
                cx.notify();
            }
            "backspace" => {
                if let Some(f) = self.server_dialog.as_mut() {
                    f.active_field().pop();
                }
                cx.notify();
            }
            "v" if cmd => {
                if let Some(t) = cx.read_from_clipboard().and_then(|i| i.text()) {
                    if let Some(f) = self.server_dialog.as_mut() {
                        let s = t.trim().to_string();
                        f.active_field().push_str(&s);
                    }
                    cx.notify();
                }
            }
            _ => {
                if cmd {
                    return;
                }
                if let Some(ch) = ks.key_char.as_ref() {
                    if !ch.is_empty() && !ch.chars().any(char::is_control) {
                        if let Some(f) = self.server_dialog.as_mut() {
                            f.active_field().push_str(ch);
                        }
                        cx.notify();
                    }
                }
            }
        }
    }

    pub(super) fn render_server_dialog(&self, cx: &Context<Self>) -> impl IntoElement {
        let t = theme();
        let form = self.server_dialog.clone().unwrap_or_default();
        let mode = form.mode;

        // Mode tabs (Quick Connect | Credentials).
        let mode_tab = |label: &'static str, m: ServerMode| {
            let active = mode == m;
            div()
                .id(label)
                .flex_1()
                .flex()
                .justify_center()
                .px_3()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .text_color(if active { rgb(t.text) } else { rgb(t.text_muted) })
                .bg(if active { rgb(t.surface) } else { rgba(0x00000000) })
                .hover(|s| s.bg(rgb(t.hover)))
                .child(label)
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    if let Some(f) = this.server_dialog.as_mut() {
                        f.mode = m;
                    }
                    cx.notify();
                }))
        };
        let tabs = div()
            .flex()
            .gap_1()
            .p_1()
            .rounded_md()
            .bg(rgb(t.bg))
            .child(mode_tab(i18n::s().quick_connect, ServerMode::Quick))
            .child(mode_tab(i18n::s().credentials, ServerMode::Credentials));

        // A labeled input row for the Credentials tab.
        let field_row = |label: &'static str, cf: CredField, value: &str, secret: bool| {
            let focused = mode == ServerMode::Credentials && form.field == cf;
            let empty = value.is_empty();
            let shown = if empty {
                label.to_string()
            } else if secret {
                "\u{2022}".repeat(value.chars().count())
            } else {
                value.to_string()
            };
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().text_xs().text_color(rgb(t.text_muted)).child(label))
                .child(
                    div()
                        .id(label)
                        .flex()
                        .items_center()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .bg(rgb(t.bg))
                        .border_1()
                        .border_color(if focused { rgb(t.accent) } else { rgb(t.border) })
                        .text_color(rgb(if empty { t.text_dim } else { t.text }))
                        .cursor_pointer()
                        .child(shown)
                        .when(focused, |d| {
                            d.child(div().w(px(1.5)).h(px(15.0)).ml(px(1.0)).bg(rgb(t.text)))
                        })
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            if let Some(f) = this.server_dialog.as_mut() {
                                f.field = cf;
                            }
                            cx.notify();
                        })),
                )
        };

        let body: AnyElement = match mode {
            ServerMode::Quick => {
                let empty = form.addr.is_empty();
                let shown = if empty {
                    i18n::s().server_example.to_owned()
                } else {
                    form.addr.clone()
                };
                let mut recent = div().flex().flex_col().gap_1();
                if !self.server_history.is_empty() {
                    recent = recent
                        .child(div().text_xs().text_color(rgb(t.text_dim)).child(i18n::s().recent));
                    for u in self.server_history.iter().take(5) {
                        let target = u.clone();
                        recent = recent.child(
                            div()
                                .id(SharedString::from(format!("srv-{u}")))
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .cursor_pointer()
                                .text_color(rgb(t.text_muted))
                                .hover(|s| s.bg(rgb(t.hover)).text_color(rgb(t.text)))
                                .child(u.clone())
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.connect_to_server(&target, cx);
                                })),
                        );
                    }
                }
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(div().text_xs().text_color(rgb(t.text_muted)).child(
                        i18n::s().server_address_hint,
                    ))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .bg(rgb(t.bg))
                            .border_1()
                            .border_color(rgb(t.accent))
                            .text_color(rgb(if empty { t.text_dim } else { t.text }))
                            .child(shown)
                            .child(div().w(px(1.5)).h(px(15.0)).ml(px(1.0)).bg(rgb(t.text))),
                    )
                    .child(recent)
                    .into_any_element()
            }
            ServerMode::Credentials => div()
                .flex()
                .flex_col()
                .gap_3()
                .child(field_row(i18n::s().optional_name, CredField::Name, &form.name, false))
                .child(field_row(i18n::s().host, CredField::Host, &form.host, false))
                .child(field_row(i18n::s().username, CredField::User, &form.user, false))
                .child(field_row(i18n::s().optional_port, CredField::Port, &form.port, false))
                .child(field_row(i18n::s().password, CredField::Password, &form.password, true))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(t.text_dim))
                        .child(i18n::s().password_keychain_hint),
                )
                .into_any_element(),
        };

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
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.server_dialog = None;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .w(px(440.0))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_5()
                    .rounded_lg()
                    .bg(rgb(t.surface))
                    .border_1()
                    .border_color(rgb(t.border_strong))
                    .shadow_lg()
                    .on_mouse_down(MouseButton::Left, |_, _, cx: &mut App| cx.stop_propagation())
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text))
                            .child(i18n::s().connect_to_server),
                    )
                    .child(tabs)
                    .child(body)
                    .child(
                        // "Reconnect on launch" toggle for this server.
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .cursor_pointer()
                            .id("srv-autoreopen")
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                if let Some(f) = this.server_dialog.as_mut() {
                                    f.auto_reopen = !f.auto_reopen;
                                }
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .w(px(16.0))
                                    .h(px(16.0))
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(rgb(t.border_strong))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .when(form.auto_reopen, |s| {
                                        s.bg(rgb(t.accent)).text_color(rgb(0xffffff))
                                    })
                                    .child(if form.auto_reopen { "✓" } else { "" }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(t.text_muted))
                                    .child(i18n::s().reconnect_on_launch),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                div()
                                    .id("srv-cancel")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .text_color(rgb(t.text))
                                    .bg(rgb(t.hover))
                                    .hover(|s| s.bg(rgb(t.selected)))
                                    .child(i18n::s().cancel)
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.server_dialog = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("srv-connect")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .text_color(rgb(0xffffff))
                                    .bg(rgb(t.accent))
                                    .hover(|s| s.bg(Theme::alpha(t.accent, 0xdd)))
                                    .child(i18n::s().connect)
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.submit_server_dialog(cx);
                                    })),
                            ),
                    ),
            )
    }

    /// First-run SSH prompt: choose how Folio authenticates over SSH.
    pub(super) fn render_ssh_prompt(&self, cx: &Context<Self>) -> impl IntoElement {
        let t = theme();
        let choice =
            |id: &'static str, title: &'static str, desc: &'static str, use_system: bool, primary: bool| {
                div()
                    .id(id)
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_3()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(rgb(t.bg))
                    .border_1()
                    .border_color(if primary { rgb(t.accent) } else { rgb(t.border) })
                    .hover(|s| s.border_color(rgb(t.accent)))
                    .child(div().text_color(rgb(t.text)).child(title))
                    .child(div().text_xs().text_color(rgb(t.text_muted)).child(desc))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.choose_ssh_mode(use_system, cx);
                    }))
            };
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
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.ssh_ask = false;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .w(px(460.0))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_5()
                    .rounded_lg()
                    .bg(rgb(t.surface))
                    .border_1()
                    .border_color(rgb(t.border_strong))
                    .shadow_lg()
                    .on_mouse_down(MouseButton::Left, |_, _, cx: &mut App| cx.stop_propagation())
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text))
                            .child(i18n::s().connect_over_ssh),
                    )
                    .child(div().text_xs().text_color(rgb(t.text_muted)).child(
                        i18n::s().ssh_auth_prompt,
                    ))
                    .child(choice(
                        "ssh-use-system",
                        i18n::s().use_ssh_config,
                        i18n::s().ssh_use_existing_desc,
                        true,
                        true,
                    ))
                    .child(choice(
                        "ssh-credentials",
                        i18n::s().ssh_per_server,
                        i18n::s().ssh_per_server_desc,
                        false,
                        false,
                    )),
            )
    }

    /// The "New Group" naming dialog.
    pub(super) fn render_group_dialog(&self, cx: &Context<Self>) -> impl IntoElement {
        let t = theme();
        let name = self.group_dialog.clone().unwrap_or_default();
        let placeholder = name.is_empty();
        let shown = if placeholder { i18n::s().group_name.to_string() } else { name.clone() };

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
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.group_dialog = None;
                cx.notify();
            }))
            .child(
                div()
                    .w(px(360.0))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_5()
                    .rounded_lg()
                    .bg(rgb(t.surface))
                    .border_1()
                    .border_color(rgb(t.border_strong))
                    .shadow_lg()
                    .on_mouse_down(MouseButton::Left, |_, _, cx: &mut App| cx.stop_propagation())
                    .child(div().text_color(rgb(t.text)).child(i18n::s().new_group))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .bg(rgb(t.bg))
                            .border_1()
                            .border_color(rgb(t.accent))
                            .text_color(rgb(if placeholder { t.text_dim } else { t.text }))
                            .child(shown),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                div()
                                    .id("grp-cancel")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .text_color(rgb(t.text))
                                    .bg(rgb(t.hover))
                                    .hover(|s| s.bg(rgb(t.selected)))
                                    .child(i18n::s().cancel)
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.group_dialog = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("grp-create")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .text_color(rgb(0xffffff))
                                    .bg(rgb(t.accent))
                                    .hover(|s| s.bg(Theme::alpha(t.accent, 0xdd)))
                                    .child(i18n::s().create)
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        if let Some(name) = this.group_dialog.clone() {
                                            this.create_group(&name, cx);
                                        }
                                    })),
                            ),
                    ),
            )
    }

    /// The sidebar right-click context menu (New Group / Remove / Delete Group).
    pub(super) fn render_sidebar_menu(&self, cx: &Context<Self>) -> impl IntoElement {
        let (x, y, target) = self.sidebar_menu.clone().expect("only when open");
        let groups_on = prefs().groups_enabled;
        let mut items: Vec<AnyElement> = Vec::new();
        match target {
            SidebarTarget::Empty => {
                if groups_on {
                    items.push(
                        ctx_item(i18n::s().new_group, cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.close_sidebar_menu(cx);
                            this.open_group_dialog(cx);
                        }))
                        .into_any_element(),
                    );
                }
            }
            SidebarTarget::Bookmark(p) => {
                if let Some(ix) = self.bookmarks.iter().position(|b| *b == p) {
                    if ix > 0 {
                        items.push(
                            ctx_item(i18n::s().move_up, cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.close_sidebar_menu(cx);
                                this.move_bookmark(ix, ix - 1, cx);
                            }))
                            .into_any_element(),
                        );
                    }
                    if ix + 1 < self.bookmarks.len() {
                        items.push(
                            ctx_item(i18n::s().move_down, cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.close_sidebar_menu(cx);
                                this.move_bookmark(ix, ix + 1, cx);
                            }))
                            .into_any_element(),
                        );
                    }
                    if self.bookmarks.len() > 1 {
                        items.push(ctx_separator().into_any_element());
                    }
                }
                items.push(
                    ctx_item(i18n::s().remove_bookmark, cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.close_sidebar_menu(cx);
                        this.remove_bookmark(&p, cx);
                    }))
                    .into_any_element(),
                );
            }
            SidebarTarget::GroupHeader(idx) => {
                if groups_on {
                    items.push(
                        ctx_item(i18n::s().new_group, cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.close_sidebar_menu(cx);
                            this.open_group_dialog(cx);
                        }))
                        .into_any_element(),
                    );
                    items.push(ctx_separator().into_any_element());
                }
                items.push(
                    ctx_item(i18n::s().delete_group, cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.close_sidebar_menu(cx);
                        this.delete_group(idx, cx);
                    }))
                    .into_any_element(),
                );
            }
            SidebarTarget::GroupMember(idx, p) => {
                items.push(
                    ctx_item(i18n::s().remove_from_group, cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.close_sidebar_menu(cx);
                        this.remove_from_group(idx, &p, cx);
                    }))
                    .into_any_element(),
                );
            }
            SidebarTarget::Volume(p) => {
                let open = p.clone();
                items.push(
                    ctx_item(i18n::s().open, cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.close_sidebar_menu(cx);
                        this.navigate_to(open.clone(), cx);
                    }))
                    .into_any_element(),
                );
                items.push(ctx_separator().into_any_element());
                items.push(
                    ctx_item(i18n::s().eject, cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.close_sidebar_menu(cx);
                        this.eject_volume(p.clone(), cx);
                    }))
                    .into_any_element(),
                );
            }
            SidebarTarget::Sftp(server) => {
                let s = server.clone();
                items.push(
                    ctx_item(i18n::s().connect, cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.close_sidebar_menu(cx);
                        this.connect_sftp(s.clone(), cx);
                    }))
                    .into_any_element(),
                );
                let s = server.clone();
                items.push(
                    ctx_item(i18n::s().edit, cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.edit_server(&s, cx);
                    }))
                    .into_any_element(),
                );
                let s = server.clone();
                items.push(
                    ctx_item(i18n::s().remove, cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.close_sidebar_menu(cx);
                        if s.use_password {
                            keychain_delete_password(&s);
                        }
                        let list: Vec<SftpServer> = sftp_servers()
                            .into_iter()
                            .filter(|x| x.display() != s.display())
                            .collect();
                        apply_sftp_servers(list, cx);
                    }))
                    .into_any_element(),
                );
            }
            SidebarTarget::Tab(pane, tab) => {
                items.push(
                    ctx_item(i18n::s().new_tab, cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.close_sidebar_menu(cx);
                        this.new_tab_in(pane, cx);
                    }))
                    .into_any_element(),
                );
                items.push(
                    ctx_item(i18n::s().duplicate_tab, cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.close_sidebar_menu(cx);
                        this.duplicate_tab(pane, tab, cx);
                    }))
                    .into_any_element(),
                );
                items.push(ctx_separator().into_any_element());
                items.push(
                    ctx_item(i18n::s().close_tab, cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.close_sidebar_menu(cx);
                        this.close_tab(pane, tab, cx);
                    }))
                    .into_any_element(),
                );
                // Only offer "Close Other Tabs" when there's more than one.
                if self.pane(pane).tabs.len() > 1 {
                    items.push(
                        ctx_item(i18n::s().close_other_tabs, cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.close_sidebar_menu(cx);
                            this.close_other_tabs(pane, tab, cx);
                        }))
                        .into_any_element(),
                    );
                }
            }
            SidebarTarget::NavBar(pane) => {
                items.push(
                    ctx_item(i18n::s().new_tab, cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.close_sidebar_menu(cx);
                        this.new_tab_in(pane, cx);
                    }))
                    .into_any_element(),
                );
                let dir = self.tab(pane).current_dir.clone();
                let is_remote = self.tab(pane).remote.is_some();
                let dc = dir.clone();
                items.push(
                    ctx_item(i18n::s().copy_path, cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.close_sidebar_menu(cx);
                        cx.write_to_clipboard(ClipboardItem::new_string(
                            dc.to_string_lossy().into_owned(),
                        ));
                    }))
                    .into_any_element(),
                );
                // Reveal-in-Finder / terminal only make sense for local folders.
                if !is_remote {
                    let dr = dir.clone();
                    items.push(
                        ctx_item(i18n::s().reveal_in_finder, cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.close_sidebar_menu(cx);
                            let _ = Command::new("open").arg(&dr).spawn();
                        }))
                        .into_any_element(),
                    );
                }
            }
        }
        if items.is_empty() {
            items.push(ctx_disabled(i18n::s().no_actions).into_any_element());
        }

        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0()
            .occlude()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.close_sidebar_menu(cx)))
            .on_mouse_down(MouseButton::Right, cx.listener(|this, _, _, cx| this.close_sidebar_menu(cx)))
            .child(
                anchored().position(point(px(x), px(y))).snap_to_window().child(
                    div()
                        .min_w(px(180.0))
                        .py_1()
                        .bg(menu_style().bg_rgba())
                        .text_color(rgb(menu_style().text))
                        .text_size(px(menu_style().font_px))
                        .rounded_md()
                        .border_1()
                        .border_color(rgb(theme().border_strong))
                        .shadow_lg()
                        .on_mouse_down(MouseButton::Left, |_, _, cx: &mut App| cx.stop_propagation())
                        .children(items),
                ),
            )
    }

    // ----- terminal mode (the bottom command bar) -----

    /// Append a line to the terminal scrollback, capped to a sane length.
    fn term_push(&mut self, line: impl Into<String>) {
        self.term_output.push(line.into());
        let n = self.term_output.len();
        if n > 400 {
            self.term_output.drain(0..n - 400);
        }
    }

    /// Run the current terminal input against the active pane's directory.
    fn run_term_command(&mut self, cx: &mut Context<Self>) {
        let pane = self.active_pane;
        let cwd = self.tab(pane).current_dir.clone();
        let cmd = self.term_input.trim().to_string();
        self.term_input.clear();
        if cmd.is_empty() {
            return;
        }
        self.term_push(format!("{} ❯ {}", path_label(&cwd), cmd));

        if cmd == "clear" {
            self.term_output.clear();
            cx.notify();
            return;
        }

        // `cd` navigates the explorer instead of spawning a shell.
        if cmd == "cd" || cmd.starts_with("cd ") {
            let arg = cmd[2..].trim();
            let target = resolve_dir(&cwd, arg);
            if target.is_dir() {
                self.navigate_in(pane, target, cx);
            } else {
                self.term_push(i18n::fmt_terminal_missing_dir(arg));
                cx.notify();
            }
            return;
        }

        // Everything else runs in a shell, rooted at the current directory.
        let output = Command::new("sh")
            .arg("-lc")
            .arg(&cmd)
            .current_dir(&cwd)
            .output();
        match output {
            Ok(out) => {
                for line in String::from_utf8_lossy(&out.stdout).lines() {
                    self.term_push(line.to_string());
                }
                for line in String::from_utf8_lossy(&out.stderr).lines() {
                    self.term_push(line.to_string());
                }
            }
            Err(e) => self.term_push(i18n::fmt_terminal_error(&e.to_string())),
        }
        // The command may have changed the directory contents.
        self.refresh_pane(pane, cx);
        self.term_scroll.set_offset(point(px(0.0), px(-1e6)));
        cx.notify();
    }

    /// Tab-completion for the terminal input: completes the last token against
    /// directory entries (and built-in commands for the first token).
    fn term_autocomplete(&mut self, cx: &mut Context<Self>) {
        let cwd = self.tab(self.active_pane).current_dir.clone();
        let input = self.term_input.clone();
        let (prefix, last) = match input.rfind(' ') {
            Some(i) => (input[..=i].to_string(), input[i + 1..].to_string()),
            None => (String::new(), input.clone()),
        };
        let is_command = prefix.is_empty();

        // Split the last token into a base directory and a partial name.
        let (base, partial) = match last.rfind('/') {
            Some(i) => (resolve_dir(&cwd, &last[..=i]), last[i + 1..].to_string()),
            None => (cwd.clone(), last.clone()),
        };

        let mut cands: Vec<(String, bool)> = list_dir_names(&base)
            .into_iter()
            .filter(|(n, _)| n.to_lowercase().starts_with(&partial.to_lowercase()))
            .collect();
        if is_command && last.rfind('/').is_none() {
            for c in ["cd", "ls", "clear", "mkdir", "rm", "cp", "mv", "open", "cat", "grep", "git"] {
                if c.starts_with(&partial) {
                    cands.push((c.to_string(), false));
                }
            }
        }
        if cands.is_empty() {
            return;
        }

        // Complete to the longest common prefix of the candidates.
        let common = longest_common_prefix(cands.iter().map(|(n, _)| n.as_str()));
        let base_str = match last.rfind('/') {
            Some(i) => last[..=i].to_string(),
            None => String::new(),
        };
        if cands.len() == 1 {
            let (name, is_dir) = &cands[0];
            let suffix = if *is_dir { "/" } else { "" };
            self.term_input = format!("{prefix}{base_str}{name}{suffix}");
        } else {
            if common.len() > partial.len() {
                self.term_input = format!("{prefix}{base_str}{common}");
            }
            // Show the options.
            let names: Vec<String> = cands.iter().map(|(n, _)| n.clone()).take(40).collect();
            self.term_push(names.join("    "));
        }
        cx.notify();
    }

    /// Keystrokes while the terminal input is focused.
    pub(super) fn handle_term_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let cmd = ks.modifiers.platform;
        match ks.key.as_str() {
            "escape" => {
                self.term_focused = false;
                cx.notify();
            }
            "enter" => self.run_term_command(cx),
            "tab" => self.term_autocomplete(cx),
            "backspace" => {
                self.term_input.pop();
                cx.notify();
            }
            "v" if cmd => {
                if let Some(t) = cx.read_from_clipboard().and_then(|i| i.text()) {
                    self.term_input.push_str(t.trim());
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

    /// The bottom terminal-mode bar: scrollback + a prompt input line.
    pub(super) fn render_terminal_bar(&self, cx: &Context<Self>) -> impl IntoElement {
        let t = theme();
        let cwd = path_label(&self.active_tab().current_dir);
        let focused = self.term_focused;

        let mut bar = div()
            .id("terminal-bar")
            .flex_none()
            .flex()
            .flex_col()
            .w_full()
            .bg(rgb(t.sidebar))
            .border_t_1()
            .border_color(rgb(if focused { t.accent } else { t.border }))
            .text_color(rgb(t.text))
            .font_family("monospace")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    this.term_focused = true;
                    window.focus(&this.focus);
                    cx.notify();
                }),
            );

        // Scrollback — only when the history toggle is on and there's output.
        if prefs().term_history && !self.term_output.is_empty() {
            let lines: Vec<AnyElement> = self
                .term_output
                .iter()
                .map(|l| {
                    div()
                        .text_xs()
                        .text_color(rgb(t.text_muted))
                        .child(l.clone())
                        .into_any_element()
                })
                .collect();
            bar = bar.child(
                div()
                    .id("terminal-out")
                    .max_h(px(140.0))
                    .overflow_y_scroll()
                    .track_scroll(&self.term_scroll)
                    .px_3()
                    .py_1()
                    .flex()
                    .flex_col()
                    .children(lines),
            );
        }

        // Prompt line.
        bar.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_2()
                .border_t_1()
                .border_color(rgb(t.border))
                .child(div().flex_none().text_color(rgb(t.accent)).child(format!("{cwd} ❯")))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(if self.term_input.is_empty() && !focused {
                            i18n::s().terminal_placeholder.to_string()
                        } else if focused {
                            format!("{}\u{2502}", self.term_input)
                        } else {
                            self.term_input.clone()
                        }),
                ),
        )
    }

    /// Move bookmark `from` to position `to` (drag-and-drop / Move Up / Down).
    pub(crate) fn move_bookmark(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        if from >= self.bookmarks.len() || from == to {
            return;
        }
        let item = self.bookmarks.remove(from);
        let to = to.min(self.bookmarks.len());
        self.bookmarks.insert(to, item);
        write_path_list("bookmarks.txt", &self.bookmarks);
        cx.notify();
    }

    /// Pin the current directory to bookmarks (no-op if already pinned).
    fn add_bookmark(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab_opt() else { return };
        let dir = tab.current_dir.clone();
        self.bookmark_path(dir, cx);
    }

    /// Pin an arbitrary path (file or folder) to the Bookmarks section.
    pub(super) fn bookmark_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if !self.bookmarks.iter().any(|b| b == &path) {
            self.bookmarks.push(path);
            write_path_list("bookmarks.txt", &self.bookmarks);
            cx.notify();
        }
    }

    /// Remove a bookmark (from the right-click "Remove Bookmark" action).
    pub(super) fn remove_bookmark(&mut self, path: &Path, cx: &mut Context<Self>) {
        let before = self.bookmarks.len();
        self.bookmarks.retain(|b| b != path);
        if self.bookmarks.len() != before {
            write_path_list("bookmarks.txt", &self.bookmarks);
            cx.notify();
        }
    }

    // ----- sidebar groups -----

    /// Open the "New Group" naming dialog.
    fn open_group_dialog(&mut self, cx: &mut Context<Self>) {
        self.sidebar_menu = None;
        self.group_dialog = Some(String::new());
        cx.notify();
    }

    /// Create a group with the given name (ignored if blank or a duplicate).
    fn create_group(&mut self, name: &str, cx: &mut Context<Self>) {
        let name = name.trim().to_string();
        if !name.is_empty() && !self.groups.iter().any(|g| g.name == name) {
            self.groups.push(Group { name, paths: Vec::new() });
            save_groups(&self.groups);
        }
        self.group_dialog = None;
        cx.notify();
    }

    /// Delete a group entirely.
    fn delete_group(&mut self, idx: usize, cx: &mut Context<Self>) {
        if idx < self.groups.len() {
            self.groups.remove(idx);
            save_groups(&self.groups);
            cx.notify();
        }
    }

    /// Add a path (file or folder) to a group.
    pub(super) fn add_to_group(&mut self, idx: usize, path: PathBuf, cx: &mut Context<Self>) {
        if let Some(g) = self.groups.get_mut(idx) {
            if !g.paths.contains(&path) {
                g.paths.push(path);
                save_groups(&self.groups);
                cx.notify();
            }
        }
    }

    /// Remove a path from a group.
    fn remove_from_group(&mut self, idx: usize, path: &Path, cx: &mut Context<Self>) {
        if let Some(g) = self.groups.get_mut(idx) {
            let before = g.paths.len();
            g.paths.retain(|p| p != path);
            if g.paths.len() != before {
                save_groups(&self.groups);
                cx.notify();
            }
        }
    }

    /// Eject the volume at `vol` off the main thread. Panes showing a folder on
    /// it move to the home folder first, so Folio itself doesn't hold it busy.
    pub(crate) fn eject_volume(&mut self, vol: PathBuf, cx: &mut Context<Self>) {
        let name = path_label(&vol);
        let keep_active = self.active_pane;
        for pane in 0..self.panes.len() {
            let Some(t) = self.tab_opt(pane) else { continue };
            if t.remote.is_none() && t.current_dir.starts_with(&vol) {
                self.navigate_in(pane, home_dir(), cx);
            }
        }
        self.active_pane = keep_active;
        clear_column_cache();
        self.set_notice_sticky(i18n::fmt_ejecting(&name), cx);
        cx.spawn(async move |this, cx| {
            let target = vol.clone();
            // Rescan the sidebar now rather than on the next 2 s refresh.
            let res = cx
                .background_spawn(async move {
                    let r = eject_mount(&target);
                    rescan_sidebar_now();
                    r
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => this.set_notice(i18n::fmt_ejected(&name), cx),
                    Err(e) => this.set_notice(i18n::fmt_eject_failed(&name, &e), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn open_sidebar_menu(&mut self, x: f32, y: f32, target: SidebarTarget, cx: &mut Context<Self>) {
        self.sidebar_menu = Some((x, y, target));
        cx.notify();
    }

    fn close_sidebar_menu(&mut self, cx: &mut Context<Self>) {
        if self.sidebar_menu.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn handle_group_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let cmd = ks.modifiers.platform;
        match ks.key.as_str() {
            "escape" => {
                self.group_dialog = None;
                cx.notify();
            }
            "enter" => {
                if let Some(name) = self.group_dialog.clone() {
                    self.create_group(&name, cx);
                }
            }
            "backspace" => {
                if let Some(s) = self.group_dialog.as_mut() {
                    s.pop();
                }
                cx.notify();
            }
            "v" if cmd => {
                if let Some(t) = cx.read_from_clipboard().and_then(|i| i.text()) {
                    if let Some(s) = self.group_dialog.as_mut() {
                        s.push_str(t.trim());
                    }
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

    /// Toggle whether a sidebar section (by key) is collapsed, and persist it.
    fn toggle_section(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.collapsed_sections.remove(&key) {
            self.collapsed_sections.insert(key);
        }
        let list: Vec<String> = self.collapsed_sections.iter().cloned().collect();
        write_string_list("collapsed_sections.txt", &list);
        cx.notify();
    }

    /// A collapsible section header: a ▾/▸ arrow + title that toggles the
    /// section, plus an optional trailing element (e.g. the Bookmarks "+").
    fn section_header_el(
        &self,
        key: &str,
        label: &str,
        trailing: Option<AnyElement>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = theme();
        let is_col = self.collapsed_sections.contains(key);
        let arrow = if is_col { "▸" } else { "▾" };
        let key = key.to_owned();
        let mut row = div()
            .flex()
            .items_center()
            .justify_between()
            .px_3()
            .pt_4()
            .pb_1()
            .child(
                div()
                    .id(SharedString::from(format!("sec-{key}")))
                    .flex()
                    .items_center()
                    .gap_1()
                    .cursor_pointer()
                    .text_xs()
                    .text_color(rgb(t.text_dim))
                    .hover(|s| s.text_color(rgb(t.text)))
                    .child(div().w(px(10.0)).child(arrow.to_string()))
                    .child(label.to_owned())
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.toggle_section(key.clone(), cx);
                    })),
            );
        if let Some(tr) = trailing {
            row = row.child(tr);
        }
        row.into_any_element()
    }

    /// Push a collapsible section header (expanded sidebar) or a divider
    /// (icon-only rail). Returns whether the section's items should be rendered.
    /// Ensure a folder's subfolders are loaded into the waterfall cache. Reads
    /// the directory off the main thread; when it lands, the tree re-renders.
    fn ensure_waterfall_children(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        if self.waterfall_children.contains_key(&dir) || self.waterfall_pending.contains(&dir) {
            return;
        }
        self.waterfall_pending.insert(dir.clone());
        cx.spawn(async move |this, cx| {
            let d = dir.clone();
            let (subs, mtime) = cx.background_spawn(async move { read_subdirs(&d) }).await;
            let _ = this.update(cx, |this, cx| {
                if let Some(m) = mtime {
                    this.waterfall_mtime.insert(dir.clone(), m);
                }
                this.waterfall_children.insert(dir.clone(), subs);
                this.waterfall_pending.remove(&dir);
                cx.notify();
            });
        })
        .detach();
    }

    /// Make sure every folder the tree will render has its children loading —
    /// the root, each expanded folder's children, and one level beyond the
    /// visible frontier so we know which rows get a disclosure triangle.
    /// Called each render, before the tree is built (which only has `&self`).
    pub(super) fn ensure_waterfall_loaded(&mut self, cx: &mut Context<Self>) {
        if !prefs().waterfall || prefs().sidebar_collapsed {
            return;
        }
        // The waterfall is local-only; remote tabs have no cheap subdir listing.
        let Some(tab) = self.active_tab_opt() else { return };
        if tab.remote.is_some() || tab.is_finder_recents() {
            return;
        }
        let root = tab.current_dir.clone();
        self.waterfall_prefetch(root, cx);
    }

    /// Load `dir`'s children, and — so every visible row knows whether to show a
    /// triangle — each child's children too. Recurse only into expanded folders.
    fn waterfall_prefetch(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        self.ensure_waterfall_children(dir.clone(), cx);
        let Some(children) = self.waterfall_children.get(&dir).cloned() else {
            return; // still loading; we'll prefetch its children next frame
        };
        for child in children {
            if self.waterfall_expanded.contains(&child) {
                self.waterfall_prefetch(child, cx);
            } else if crate::macos::has_full_disk_access() {
                // One level ahead: enough to know if it has subfolders.
                self.ensure_waterfall_children(child, cx);
            }
        }
    }

    /// Expand or collapse a folder in the waterfall tree.
    fn toggle_waterfall(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        if self.waterfall_expanded.contains(&dir) {
            self.waterfall_expanded.remove(&dir);
        } else {
            self.waterfall_expanded.insert(dir.clone());
            self.ensure_waterfall_children(dir, cx);
        }
        cx.notify();
    }

    /// Watcher hook: re-stat every cached waterfall folder and invalidate any
    /// whose mtime changed, so the tree live-refreshes when files appear or
    /// disappear. Runs off the main thread; returns true if anything changed.
    pub(super) fn refresh_waterfall(&mut self, cx: &mut Context<Self>) {
        if !prefs().waterfall || self.waterfall_mtime.is_empty() {
            return;
        }
        let paths: Vec<PathBuf> = self.waterfall_mtime.keys().cloned().collect();
        cx.spawn(async move |this, cx| {
            let sampled = paths.clone();
            let stats = cx
                .background_spawn(async move {
                    sampled
                        .iter()
                        .map(|d| fs::metadata(d).ok().and_then(|m| m.modified().ok()))
                        .collect::<Vec<Option<SystemTime>>>()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let mut dirty = false;
                for (dir, cur) in paths.into_iter().zip(stats) {
                    match (this.waterfall_mtime.get(&dir).copied(), cur) {
                        // Folder changed on disk: drop the cache so the next
                        // render reloads it via `ensure_waterfall_children`.
                        (Some(prev), Some(now)) if prev != now => {
                            this.waterfall_children.remove(&dir);
                            this.waterfall_mtime.remove(&dir);
                            dirty = true;
                        }
                        // Folder vanished: forget it entirely.
                        (Some(_), None) => {
                            this.waterfall_children.remove(&dir);
                            this.waterfall_mtime.remove(&dir);
                            this.waterfall_expanded.remove(&dir);
                            dirty = true;
                        }
                        _ => {}
                    }
                }
                if dirty {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Append the waterfall folder tree (rooted at the active dir) to `items`.
    fn render_waterfall(
        &self,
        items: &mut Vec<AnyElement>,
        key: &mut usize,
        current: &Path,
        cx: &Context<Self>,
    ) {
        let root = self.active_tab().current_dir.clone();
        items.push(self.section_header_el("WATERFALL", i18n::s().sidebar_waterfall, None, cx));
        if self.collapsed_sections.contains("WATERFALL") {
            return;
        }
        let mut rows: Vec<AnyElement> = Vec::new();
        self.waterfall_rows(&root, 0, key, current, &mut rows, cx);
        if rows.is_empty() {
            items.push(empty_hint(i18n::s().no_subfolders).into_any_element());
        } else {
            items.append(&mut rows);
        }
    }

    /// Depth-first: render each subfolder of `dir`, recursing into expanded ones
    /// so children appear indented directly beneath their parent.
    fn waterfall_rows(
        &self,
        dir: &Path,
        depth: usize,
        key: &mut usize,
        current: &Path,
        out: &mut Vec<AnyElement>,
        cx: &Context<Self>,
    ) {
        let Some(children) = self.waterfall_children.get(dir) else {
            return;
        };
        let t = theme();
        for child in children {
            *key += 1;
            let expanded = self.waterfall_expanded.contains(child);
            let active = child.as_path() == current;
            let label = path_label(child);
            let indent = 8.0 + depth as f32 * 12.0;
            // Without speculative reads, let the user expand an unknown folder on demand.
            let has_subdirs = self
                .waterfall_children
                .get(child)
                .map(|v| !v.is_empty())
                .unwrap_or_else(|| !crate::macos::has_full_disk_access());

            let toggle_target = child.clone();
            let nav_target = child.clone();
            let mut row = div()
                .id(("wf", *key))
                .flex()
                .items_center()
                .gap_1()
                .mx_2()
                .py_1()
                .pr_2()
                .rounded_md()
                .cursor_pointer()
                .text_color(rgb(if active { t.text } else { t.text_muted }));
            row = if active {
                row.bg(rgb(t.surface))
            } else {
                row.hover(|s| s.bg(rgb(t.hover))).active(|s| s.bg(rgb(t.selected)))
            };
            // Disclosure triangle (or a blank spacer of the same width so names
            // stay aligned whether or not a folder can expand).
            let tri = if has_subdirs {
                let arrow = if expanded { "▾" } else { "▸" };
                div()
                    .id(("wf-tri", *key))
                    .w(px(12.0))
                    .flex()
                    .justify_center()
                    .text_color(rgb(t.text_dim))
                    .hover(|s| s.text_color(rgb(t.text)))
                    .child(arrow)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.toggle_waterfall(toggle_target.clone(), cx);
                        cx.stop_propagation();
                    }))
                    .into_any_element()
            } else {
                div().w(px(12.0)).into_any_element()
            };
            let row = crate::ui_widgets::folder_drag_row(row, child.clone(), None, label.clone())
                .pl(px(indent))
                .child(tri)
                .child(icon_element(child, true))
                .child(div().min_w_0().overflow_hidden().child(label))
                // Clicking the row (name/icon) opens the folder in the pane.
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.navigate_to(nav_target.clone(), cx);
                }));
            out.push(row.into_any_element());

            if expanded && has_subdirs {
                self.waterfall_rows(child, depth + 1, key, current, out, cx);
            }
        }
    }

    fn begin_section(
        &self,
        items: &mut Vec<AnyElement>,
        key: &str,
        label: &str,
        sidebar_collapsed: bool,
        cx: &Context<Self>,
    ) -> bool {
        if sidebar_collapsed {
            push_divider(items);
            return true;
        }
        items.push(self.section_header_el(key, label, None, cx));
        !self.collapsed_sections.contains(key)
    }

    pub(super) fn render_sidebar(&self, cx: &Context<Self>) -> impl IntoElement {
        let current = self.active_tab_opt().map(|t| t.current_dir.as_path()).unwrap_or(Path::new(""));
        let collapsed = prefs().sidebar_collapsed;
        let mut items: Vec<AnyElement> = Vec::new();
        let mut key = 0usize;

        // --- Collapse / expand toggle (always present) ---
        let chevron = if collapsed { "»" } else { "«" };
        items.push(
            div()
                .id("sidebar-toggle")
                .flex()
                .items_center()
                .when(collapsed, |d| d.justify_center())
                .when(!collapsed, |d| d.justify_end())
                .px_2()
                .pt_2()
                .pb_1()
                .cursor_pointer()
                .text_color(rgb(theme().text_dim))
                .hover(|s| s.text_color(rgb(theme().text)))
                .child(chevron)
                .tooltip(tip(if collapsed { i18n::s().expand_sidebar } else { i18n::s().collapse_sidebar }))
                .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                    let mut np = prefs();
                    np.sidebar_collapsed = !np.sidebar_collapsed;
                    apply_prefs(np, cx);
                    cx.notify();
                }))
                .into_any_element(),
        );

        // --- Favorites (Applications, Documents, …) ---
        if self.begin_section(&mut items, "FAVORITES", i18n::s().sidebar_favorites, collapsed, cx) {
            let favorites = sidebar_favorites();
            if finder_favorites_needs_permission() {
                let s = i18n::s();
                items.push(sidebar_access_row(
                    "finder-favorites-access", s.finder_favorites_access, s.finder_favorites_access_tip, collapsed,
                ));
            } else {
                for fav in favorites {
                    let path = fav.path;
                    if !cached_is_dir(&path) {
                        continue;
                    }
                    push_nav(
                        &mut items,
                        cx,
                        &mut key,
                        fav.slug.map(|slug| i18n::favorite_display(slug).to_owned()).unwrap_or(fav.label),
                        fav.icon_key,
                        path,
                        current,
                        collapsed,
                    );
                }
            }
        }

        // --- Bookmarks (with a "+" to pin the current folder) ---
        let show_bookmarks = if collapsed {
            push_divider(&mut items);
            items.push(
                div()
                    .id("add-bookmark")
                    .flex()
                    .items_center()
                    .justify_center()
                    .mx_1()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .text_color(rgb(theme().text_dim))
                    .hover(|s| s.bg(rgb(theme().hover)).text_color(rgb(theme().text)))
                    .child("+")
                    .tooltip(tip(i18n::s().pin_current_folder))
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.add_bookmark(cx);
                    }))
                    .into_any_element(),
            );
            true
        } else {
            let plus = div()
                .id("add-bookmark")
                .cursor_pointer()
                .px_1()
                .text_color(rgb(theme().text_dim))
                .hover(|s| s.text_color(rgb(theme().text)))
                .child("+")
                .tooltip(tip(i18n::s().pin_current_folder))
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.add_bookmark(cx);
                }))
                .into_any_element();
            items.push(self.section_header_el("BOOKMARKS", i18n::s().sidebar_bookmarks, Some(plus), cx));
            !self.collapsed_sections.contains("BOOKMARKS")
        };
        if show_bookmarks {
            if self.bookmarks.is_empty() {
                if !collapsed {
                    items.push(empty_hint(i18n::s().pin_folder_hint).into_any_element());
                }
            } else {
                for (i, p) in self.bookmarks.iter().enumerate() {
                    push_bookmark_nav(&mut items, cx, &mut key, i, p.clone(), current, collapsed);
                }
            }
        }

        // --- Groups (user-defined; only when the feature is enabled) ---
        if prefs().groups_enabled {
            for (gidx, g) in self.groups.iter().enumerate() {
                if collapsed {
                    push_divider(&mut items);
                    for p in &g.paths {
                        push_group_member(&mut items, cx, &mut key, gidx, p.clone(), current, true);
                    }
                    continue;
                }
                let ckey = format!("group:{}", g.name);
                let is_col = self.collapsed_sections.contains(&ckey);
                let arrow = if is_col { "▸" } else { "▾" };
                let toggle_key = ckey.clone();
                items.push(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px_3()
                        .pt_4()
                        .pb_1()
                        .child(
                            div()
                                .id(SharedString::from(format!("grp-{gidx}")))
                                .flex()
                                .items_center()
                                .gap_1()
                                .cursor_pointer()
                                .text_xs()
                                .text_color(rgb(theme().text_dim))
                                .hover(|s| s.text_color(rgb(theme().text)))
                                .child(div().w(px(10.0)).child(arrow.to_string()))
                                .child(g.name.to_uppercase())
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.toggle_section(toggle_key.clone(), cx);
                                }))
                                .on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                        let (x, y) = (
                                            f64::from(ev.position.x) as f32,
                                            f64::from(ev.position.y) as f32,
                                        );
                                        this.open_sidebar_menu(
                                            x,
                                            y,
                                            SidebarTarget::GroupHeader(gidx),
                                            cx,
                                        );
                                        cx.stop_propagation();
                                    }),
                                ),
                        )
                        .into_any_element(),
                );
                if !is_col {
                    if g.paths.is_empty() {
                        items.push(empty_hint(i18n::s().add_to_group_hint).into_any_element());
                    } else {
                        for p in &g.paths {
                            push_group_member(&mut items, cx, &mut key, gidx, p.clone(), current, false);
                        }
                    }
                }
            }
        }

        // --- Recents (count is user-configurable; 0 hides the section) ---
        let recent_limit = prefs().recent_limit;
        if recent_limit > 0 && self.begin_section(&mut items, "RECENTS", i18n::s().sidebar_recents, collapsed, cx) {
            if self.recents.is_empty() {
                if !collapsed {
                    items.push(empty_hint(i18n::s().no_recent_folders).into_any_element());
                }
            } else {
                for p in self.recents.iter().take(recent_limit) {
                    push_nav(
                        &mut items,
                        cx,
                        &mut key,
                        path_label(p),
                        FOLDER_KEY.to_string(),
                        p.clone(),
                        current,
                        collapsed,
                    );
                }
            }
        }

        // --- Cloud (Dropbox, Google Drive, iCloud, …) ---
        let (cloud, volumes) = sidebar_locations();
        let cloud_denied = cloud_storage_needs_permission();
        if (cloud_denied || !cloud.is_empty())
            && self.begin_section(&mut items, "CLOUD", i18n::s().sidebar_cloud, collapsed, cx)
        {
            if cloud_denied {
                let s = i18n::s();
                items.push(sidebar_access_row(
                    "cloud-storage-access", s.cloud_storage_access, s.cloud_storage_access_tip, collapsed,
                ));
            } else {
                for (label, path) in cloud {
                    let icon_key = path.to_string_lossy().into_owned();
                    push_nav(&mut items, cx, &mut key, label, icon_key, path, current, collapsed);
                }
            }
        }

        // --- Servers (the Mac, mounted volumes/shares, Connect to Server) ---
        if self.begin_section(&mut items, "SERVERS", i18n::s().sidebar_servers, collapsed, cx) {
            // Servers holds real servers/shares: mounted (browseable) volumes,
            // saved SFTP servers, and Connect to Server. The boot disk and home
            // live in Favorites, so they aren't duplicated here.
            for (label, path) in volumes {
                push_volume_nav(&mut items, cx, &mut key, label, path, current, collapsed);
            }
            // Saved SFTP servers — click to connect and browse remotely.
            for server in sftp_servers() {
                key += 1;
                let s = server.clone();
                let label = server.name.clone();
                let tip_text = format!("{}\nsftp://{}", server.name, server.display());
                let row = div()
                    .id(("sftp", key))
                    .flex()
                    .items_center()
                    .rounded_md()
                    .cursor_pointer()
                    .text_color(rgb(theme().text_muted))
                    .hover(|s| s.bg(rgb(theme().hover)).text_color(rgb(theme().text)));
                let row = if collapsed {
                    row.mx_1().py_1().justify_center().child("🖧")
                } else {
                    row.mx_2()
                        .px_2()
                        .py_1()
                        .gap_2()
                        .child(div().w(px(16.0)).flex().justify_center().child("🖧"))
                        .child(div().min_w_0().truncate().child(label))
                };
                let s2 = server.clone();
                items.push(
                    row.tooltip(tip(tip_text))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.connect_sftp(s.clone(), cx);
                        }))
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                let (x, y) = (
                                    f64::from(ev.position.x) as f32,
                                    f64::from(ev.position.y) as f32,
                                );
                                this.open_sidebar_menu(x, y, SidebarTarget::Sftp(s2.clone()), cx);
                                cx.stop_propagation();
                            }),
                        )
                        .into_any_element(),
                );
            }
            // "Connect to Server…" action row.
            let base = div()
                .id("connect-server")
                .flex()
                .items_center()
                .rounded_md()
                .cursor_pointer()
                .text_color(rgb(theme().text_muted))
                .hover(|s| s.bg(rgb(theme().hover)).text_color(rgb(theme().text)));
            let base = if collapsed {
                base.mx_1().py_1().justify_center().child("🌐")
            } else {
                base.mx_2()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .child(div().w(px(16.0)).flex().justify_center().child("🌐"))
                    .child(i18n::s().connect_to_server_menu)
            };
            items.push(
                base.tooltip(tip(i18n::s().connect_to_server_menu))
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.open_server_dialog(cx);
                    }))
                    .into_any_element(),
            );
        }

        // --- Waterfall: an inline, expandable folder tree of the active dir ---
        if prefs().waterfall && !collapsed && self.active_tab_opt().is_some_and(|t| t.remote.is_none() && !t.is_finder_recents()) {
            self.render_waterfall(&mut items, &mut key, current, cx);
        }

        let groups_on = prefs().groups_enabled;
        div()
            .id("sidebar")
            .flex_none()
            .w(px(if collapsed { SIDEBAR_COLLAPSED_W } else { SIDEBAR_W }))
            .h_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .pb_3()
            .bg(rgb(theme().sidebar))
            .border_r_1()
            .border_color(rgb(theme().border))
            // Right-click empty sidebar space → "New Group" (when enabled).
            .when(groups_on, |d| {
                d.on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                        let (x, y) = (
                            f64::from(ev.position.x) as f32,
                            f64::from(ev.position.y) as f32,
                        );
                        this.open_sidebar_menu(x, y, SidebarTarget::Empty, cx);
                    }),
                )
            })
            .children(items)
    }
}
