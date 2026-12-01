use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, ClickEvent, Context, CursorStyle, div, FontWeight, HighlightStyle, ImageSource,
    img, MouseButton, MouseDownEvent, ObjectFit, point, prelude::*, px, relative, rgb, rgba, ScrollHandle,
    StyledText, uniform_list, UniformListScrollHandle,
};

use crate::i18n;
use crate::fs_listing::{fingerprint, info_cache_insert};
use crate::fs_ops::{is_image, is_pdf};
use crate::macos::{icon_element_sized, ns_view_ptr};
use crate::model::{items_label, path_label, RENAME_ERR_COLOR, ViewMode};
use crate::prefs::{apply_prefs, prefs};
use crate::preview::{
    format_duration, MediaAction, MediaPlayback, MediaState,
    build_preview, build_preview_content, cache_pdf_page, cache_preview, cached_pdf_meta,
    cached_pdf_page, cached_preview, gather_info, img_el, insert_pdf_page, lookup_info, MediaField,
    lookup_pdf_count, lookup_pdf_page, lookup_preview, media_kind, PDF_COUNT_CACHE,
    PDF_INFLIGHT, PDF_META, pdf_meta, PDF_VIEW_W, pdf_width_bucket, PdfMeta, drop_images, insert_gallery_preview,
    preview_frame, preview_note, preview_placeholder, preview_stamp,
    PREVIEW_W_DEFAULT, PreviewContent, remote_preview_temp, render_md_block, render_pdf_page,
    render_pdf_page_cg,
};
use crate::settings::{info_row, settings_title};
use crate::sftp::sftp_batch;
use crate::theme::{Theme, theme, theme_is_dark};
use super::Folio;

impl Folio {

    /// Gather file info for `path` in the background (once), then repaint.
    pub(super) fn ensure_info(&self, path: PathBuf, cx: &mut Context<Self>) {
        // Only gather info when the Information panel is actually shown.
        if !prefs().info || lookup_info(&path).is_some() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let p = path.clone();
            let (info, fp) = cx.background_spawn(async move { (gather_info(&p), fingerprint(&p)) }).await;
            let _ = this.update(cx, |_, cx| {
                info_cache_insert(path, info, fp);
                cx.notify();
            });
        })
        .detach();
    }

    /// Build a preview for `path` in the background (once), then repaint.
    pub(super) fn ensure_gallery_preview(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if lookup_preview(&path).is_some() {
            return;
        }
        // The debounce follows this window's selection. Another window can
        // keep its own request alive if this one closes or changes selection.
        if !self.gallery_pending.insert(path.clone()) {
            return;
        }
        cx.spawn(async move |this, cx| {
            // Debounce: holding an arrow key focuses a new item every few ms.
            // Only preview the item the selection settles on, rather than
            // queueing a QuickLook request for every row passed over.
            cx.background_executor()
                .timer(Duration::from_millis(120))
                .await;
            let still_focused = this
                .update(cx, |this, _| {
                    let focused = this.panes
                        .iter()
                        .flat_map(|p| p.tabs.iter())
                        .any(|t| t.view == ViewMode::Gallery && t.anchor.as_deref() == Some(path.as_path()));
                    if !focused {
                        this.gallery_pending.remove(&path);
                    }
                    focused
                })
                .unwrap_or(false);
            if !still_focused {
                return;
            }
            let p = path.clone();
            let img = cx.background_spawn(async move { build_preview(&p) }).await;
            let _ = this.update(cx, |this, cx| {
                this.gallery_pending.remove(&path);
                if this.has_gallery_tabs() {
                    drop_images(insert_gallery_preview(path, img), cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Render one page of a PDF for the inspector pager in the background
    /// (once), recording the document's page count along the way.
    pub(super) fn ensure_pdf_page(&self, path: PathBuf, page: usize, cx: &mut Context<Self>) {
        if !self.has_tabs() || !is_pdf(&path) || lookup_pdf_page(&path, page).is_some() {
            return;
        }
        // Remote PDFs live in a downloaded temp copy; render pages from there
        // but key the cache by the remote path (what the inspector looks up).
        let src = if self.active_tab().remote.is_some() {
            remote_preview_temp(&path)
        } else {
            path.clone()
        };
        cx.spawn(async move |this, cx| {
            let p = src.clone();
            let out = cx.background_spawn(async move { render_pdf_page(&p, page) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.inspector_closed { return; }
                match out {
                    Some((img, count)) => {
                        drop_images(insert_pdf_page(path.clone(), page, Some(img)), cx);
                        PDF_COUNT_CACHE.with(|c| {
                            c.borrow_mut().insert(path.clone(), count);
                        });
                        // Have the second page ready before the first ‹ › click.
                        if page == 0 && count > 1 {
                            this.ensure_pdf_page(path, 1, cx);
                        }
                    }
                    None => drop_images(insert_pdf_page(path, page, None), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Preview a remote (SFTP) file: download it once to a temp cache, build the
    /// preview from that local copy, and store the result under the *remote*
    /// path so the inspector's cache lookups find it. Limited to images and
    /// PDFs under a size cap so we never pull a huge binary just to preview it.
    pub(super) fn ensure_remote_preview(&mut self, pane: usize, remote_path: PathBuf, cx: &mut Context<Self>) {
        if !prefs().preview || (self.inspector_closed && self.tab(pane).view != ViewMode::Gallery)
            || lookup_preview(&remote_path).is_some()
        {
            return;
        }
        let Some(server) = self.tab(pane).remote.clone() else {
            return;
        };
        // Only fetch types worth previewing.
        if !is_image(&remote_path) && !is_pdf(&remote_path) {
            return;
        }
        if self.gallery_pending.contains(&remote_path) { return; }
        let tab = self.tab(pane);
        let size = tab.entries.iter().find(|e| e.path(&tab.current_dir) == remote_path).map_or(0, |e| e.size);
        // Cap the download; mark oversized files unavailable so we don't retry.
        const MAX_PREVIEW_BYTES: u64 = 40 * 1024 * 1024;
        if size > MAX_PREVIEW_BYTES {
            drop_images(insert_gallery_preview(remote_path, None), cx);
            cx.notify();
            return;
        }
        self.gallery_pending.insert(remote_path.clone());
        let use_system = prefs().ssh_use_system;
        let want_pdf = !self.inspector_closed && is_pdf(&remote_path);
        cx.spawn(async move |this, cx| {
            let s = server.clone();
            let rp = remote_path.clone();
            let built = cx
                .background_spawn(async move {
                    let local = remote_preview_temp(&rp);
                    if let Some(parent) = local.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    // Fetch a fresh copy (the remote file may have changed).
                    let r = rp.to_string_lossy().replace('"', "");
                    let l = local.to_string_lossy().replace('"', "");
                    let script = format!("get \"{r}\" \"{l}\"");
                    match sftp_batch(&s, &script, use_system) {
                        Ok(_) => {
                            let img = build_preview(&local);
                            let pdf = if want_pdf { render_pdf_page(&local, 0) } else { None };
                            Some((img, pdf))
                        }
                        Err(_) => None,
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.gallery_pending.remove(&remote_path);
                if this.inspector_closed && !this.has_gallery_tabs() { return; }
                match built {
                    Some((img, pdf)) => {
                        drop_images(insert_gallery_preview(remote_path.clone(), img), cx);
                        if let Some((pimg, count)) = pdf.filter(|_| !this.inspector_closed) {
                            drop_images(insert_pdf_page(remote_path.clone(), 0, Some(pimg)), cx);
                            PDF_COUNT_CACHE
                                .with(|c| c.borrow_mut().insert(remote_path.clone(), count));
                        }
                    }
                    // Download/build failed → cache "unavailable" (shows the icon).
                    None => {
                        drop_images(insert_gallery_preview(remote_path, None), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ----- preview pane -----

    /// Load the preview for `path`: instant from the cache when the file is
    /// unchanged, otherwise built off-thread after a short debounce (so
    /// holding an arrow key doesn't build every row). Only the newest request
    /// lands; older ones are dropped when they finish. The previous preview
    /// stays up meanwhile, and a spinner shows only if the load runs long.
    pub(super) fn request_preview(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.inspector_closed || !prefs().preview {
            return;
        }
        if self.preview_for.as_ref() != Some(&path) {
            self.preview_for = Some(path.clone());
            self.preview_text_scroll = UniformListScrollHandle::new();
            self.preview_scroll = ScrollHandle::new();
            self.pdf_scroll = UniformListScrollHandle::new();
            self.pdf_zoom = 1.0;
            if is_pdf(&path) && prefs().preview_pages {
                self.ensure_pdf_meta(path.clone(), cx);
            }
        }
        if cached_preview(&path).is_some() {
            self.preview_loading = None;
            cx.notify();
            return;
        }
        self.preview_req += 1;
        let req = self.preview_req;
        self.preview_loading = Some((path.clone(), Instant::now()));
        let dark = theme_is_dark();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(75)).await;
            if !matches!(this.update(cx, |this, _| this.preview_req == req), Ok(true)) {
                return;
            }
            let p = path.clone();
            let (stamp, content) = cx
                .background_spawn(async move { (preview_stamp(&p), build_preview_content(&p, dark)) })
                .await;
            let content = Arc::new(content);
            let _ = this.update(cx, |this, cx| {
                // Cache it even if superseded — moving back is then instant.
                if this.inspector_closed { return; }
                drop_images(cache_preview(path, stamp, content.clone()), cx);
                if this.preview_req == req {
                    this.preview_loading = None;
                    this.preview_last = Some(Arc::downgrade(&content));
                }
                cx.notify();
            });
        })
        .detach();
        // Repaint once the spinner threshold passes, if still loading.
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(130)).await;
            let _ = this.update(cx, |this, cx| {
                if this.preview_req == req && this.preview_loading.is_some() {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn media_hide(&mut self) {
        self.media_scrub = None;
        self.media_updates = None;
        self.media = None;
    }

    fn has_gallery_tabs(&self) -> bool {
        self.panes.iter().flat_map(|p| &p.tabs).any(|tab| tab.view == ViewMode::Gallery)
    }

    fn other_window_uses(&self, cx: &Context<Self>, uses: impl Fn(&Self) -> bool) -> bool {
        cx.global::<crate::FolioWindows>().handles.iter()
            .filter(|w| w.window_id() != self.window.window_id())
            .any(|w| w.read(cx).map_or(true, &uses))
    }

    pub(super) fn trim_gallery_if_unused(&self, cx: &mut Context<Self>) {
        if !self.has_gallery_tabs() && !self.other_window_uses(cx, Self::has_gallery_tabs) {
            crate::preview::clear_gallery_previews(cx);
        }
    }

    pub(super) fn inspector_did_close(&mut self, cx: &mut Context<Self>) {
        self.media_hide();
        self.preview_req = self.preview_req.wrapping_add(1);
        self.preview_loading = None;
        self.preview_last = None;
        if !self.other_window_uses(cx, |w| !w.inspector_closed) {
            crate::preview::clear_inspector_previews(cx);
        }
    }

    pub(super) fn toggle_inspector(&mut self, cx: &mut Context<Self>) {
        let mut p = prefs();
        let had_preview = p.preview;
        p.toggle_inspector(&mut self.inspector_closed);
        if p.preview != had_preview {
            apply_prefs(p, cx);
        }
        if self.inspector_closed {
            self.inspector_did_close(cx);
        } else {
            crate::macos::quick_look::close_if_visible();
            if let Some(path) = self.active_tab_opt().and_then(|t| t.anchor.clone()) {
                if self.active_tab().remote.is_none() {
                    self.request_preview(path.clone(), cx);
                    self.ensure_info(path, cx);
                } else if lookup_preview(&path).is_none() {
                    self.ensure_remote_preview(self.active_pane, path, cx);
                } else if prefs().preview_pages && is_pdf(&path) {
                    self.ensure_pdf_page(path, self.preview_page, cx);
                }
            }
        }
        cx.notify();
    }

    /// Scroll the preview from the file list (⌥↑ / ⌥↓): text by lines,
    /// everything else by pixels.
    pub(super) fn scroll_preview(&mut self, down: bool, cx: &mut Context<Self>) {
        let step = if down { -120.0 } else { 120.0 };
        let text = self.preview_text_scroll.0.borrow().base_handle.clone();
        let pdf = self.pdf_scroll.0.borrow().base_handle.clone();
        for h in [&text, &pdf, &self.preview_scroll] {
            let o = h.offset();
            let max = h.max_offset();
            let y = (f32::from(o.y) + step).clamp(-f32::from(max.height), 0.0);
            h.set_offset(point(o.x, px(y)));
        }
        cx.notify();
    }

    /// Header of the preview: icon, name, and "kind · size · modified".
    fn render_preview_header(&self, sel: &Path, cx: &Context<Self>) -> AnyElement {
        let t = theme();
        let is_dir = sel.is_dir();
        let sub = lookup_info(sel)
            .map(|i| {
                let mut parts = vec![i.kind(sel)];
                if !is_dir {
                    parts.push(i.size.clone());
                }
                parts.push(i.modified());
                parts.join(" · ")
            })
            .unwrap_or_default();
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap_3()
            .child(icon_element_sized(sel, is_dir, 36.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().truncate().text_color(rgb(t.text)).font_weight(FontWeight::SEMIBOLD).child(path_label(sel)))
                    .child(div().truncate().text_xs().text_color(rgb(t.text_dim)).child(sub)),
            )
            .child(div().id("inspector-close").flex_none().px_2().rounded_md().cursor_pointer()
                .hover(|d| d.bg(rgb(t.hover))).tooltip(crate::ui_widgets::tip(i18n::s().close_inspector))
                .child("×").on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.inspector_closed = true;
                    this.inspector_did_close(cx);
                    cx.notify();
                })))
            .into_any_element()
    }

    /// The preview itself, filling its container: the built content for
    /// `sel`, or the previous preview (dimmed) / a spinner while it loads.
    fn render_preview_body(&self, pane: usize, sel: &Path, cx: &Context<Self>) -> AnyElement {
        let t = theme();
        let p = prefs();
        // Local PDFs: every page in a continuous, zoomable scroll.
        if p.preview_pages && is_pdf(sel) && self.active_tab().remote.is_none() {
            if let Some(Some(meta)) = cached_pdf_meta(sel) {
                return self.render_pdf_view(sel, meta, cx);
            }
        }
        // Remote PDFs page through the downloaded copy's pages.
        if p.preview_pages && is_pdf(sel) {
            let count = lookup_pdf_count(sel);
            let page = self.preview_page.min(count.unwrap_or(1).saturating_sub(1));
            if let Some(handle) = lookup_pdf_page(sel, page).flatten() {
                let mut body = preview_frame(img(ImageSource::Render(handle)).size_full().object_fit(ObjectFit::Contain).into_any_element(), true);
                if let Some(count) = count.filter(|&c| c > 1) {
                    body = body.child(self.pdf_pager(sel, page, count, cx));
                }
                return body.into_any_element();
            }
        }
        let loading = self.preview_loading.as_ref().filter(|(lp, _)| lp == sel);
        let (content, stale) = match cached_preview(sel) {
            Some(c) => (Some(c), false),
            None => (self.preview_last.as_ref().and_then(|last| last.upgrade()).filter(|_| loading.is_some()), true),
        };
        let spinner = loading.is_some_and(|(_, at)| at.elapsed() >= Duration::from_millis(120));
        let body = match content {
            Some(c) => self.render_preview_content(sel, &c, pane == self.active_pane && !stale, cx),
            None if loading.is_some() => div().into_any_element(),
            None => preview_placeholder(sel, i18n::s().no_preview),
        };
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(div().flex_1().min_h_0().flex().flex_col().when(stale, |d| d.opacity(0.45)).child(body))
            .when(spinner, |d| {
                d.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .px_3()
                                .py_1()
                                .rounded_full()
                                .bg(Theme::alpha(t.surface, 0xee))
                                .text_xs()
                                .text_color(rgb(t.text_muted))
                                .child(i18n::s().loading_preview),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_preview_content(&self, sel: &Path, content: &Arc<PreviewContent>, active: bool, cx: &Context<Self>) -> AnyElement {
        let t = theme();
        match &**content {
            PreviewContent::Image(handle) => {
                preview_frame(img(ImageSource::Render(handle.clone())).size_full().object_fit(ObjectFit::Contain).into_any_element(), is_pdf(sel))
                    .into_any_element()
            }
            PreviewContent::Text { lines, truncated } => {
                let n = lines.len();
                let max_chars = lines.iter().map(|l| l.text.chars().count()).max().unwrap_or(0);
                let gutter = (n.max(1).ilog10() as f32 + 1.0) * 7.5 + 10.0;
                let content = content.clone();
                let truncated = *truncated;
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .rounded_md()
                    .bg(rgb(t.bg))
                    .border_1()
                    .border_color(rgb(t.border))
                    .overflow_hidden()
                    .child(
                        div().id("preview-text-hscroll").flex_1().min_h_0().overflow_x_scroll().child(
                        uniform_list("preview-text", n, move |range, _, _| {
                            let PreviewContent::Text { lines, .. } = &*content else { return Vec::new() };
                            let t = theme();
                            range
                                .map(|ix| {
                                    let line = &lines[ix];
                                    let styled = StyledText::new(line.text.clone()).with_highlights(
                                        line.spans.iter().map(|(r, c)| {
                                            (r.clone(), HighlightStyle { color: Some(rgb(*c).into()), ..Default::default() })
                                        }),
                                    );
                                    div()
                                        .flex()
                                        .h(px(17.0))
                                        .text_xs()
                                        .font_family("Menlo")
                                        .whitespace_nowrap()
                                        .child(
                                            div()
                                                .flex_none()
                                                .w(px(gutter))
                                                .pr_2()
                                                .flex()
                                                .justify_end()
                                                .text_color(rgb(t.text_dim))
                                                .child((ix + 1).to_string()),
                                        )
                                        .child(div().flex_none().text_color(rgb(t.text)).child(styled))
                                        .into_any_element()
                                })
                                .collect()
                        })
                        .w(px(gutter + max_chars as f32 * 7.4 + 24.0)).min_w_full().h_full()
                        .py_1()
                        .track_scroll(self.preview_text_scroll.clone())),
                    )
                    .when(truncated, |d| d.child(preview_note(i18n::s().preview_text_limit)))
                    .into_any_element()
            }
            PreviewContent::Markdown(blocks) => div()
                .id("preview-md")
                .flex_1()
                .min_h_0()
                .overflow_scroll()
                .track_scroll(&self.preview_scroll)
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .rounded_md()
                .bg(rgb(t.bg))
                .border_1()
                .border_color(rgb(t.border))
                .text_sm()
                .text_color(rgb(t.text))
                .children(blocks.iter().map(render_md_block))
                .into_any_element(),
            PreviewContent::Table { rows, truncated } => {
                let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
                let mut grid = div().flex_none().min_w(px(120.0 * columns as f32)).flex().flex_col().text_xs();
                for (r, row) in rows.iter().enumerate() {
                    let mut line = div().flex_none().min_h(px(20.0)).flex().when(r == 0, |d| d.font_weight(FontWeight::SEMIBOLD).bg(rgb(t.surface)));
                    for cell in row {
                        line = line.child(
                            div()
                                .flex_none()
                                .w(px(120.0))
                                .px_2()
                                .py_0p5()
                                .truncate()
                                .border_r_1()
                                .border_b_1()
                                .border_color(rgb(t.border))
                                .child(cell.clone()),
                        );
                    }
                    grid = grid.child(line);
                }
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .rounded_md()
                    .bg(rgb(t.bg))
                    .border_1()
                    .border_color(rgb(t.border))
                    .overflow_hidden()
                    .child(
                        div()
                            .id("preview-table")
                            .flex_1()
                            .min_h_0()
                            .overflow_scroll()
                            .track_scroll(&self.preview_scroll)
                            .text_color(rgb(t.text))
                            .child(grid),
                    )
                    .when(*truncated, |d| d.child(preview_note(i18n::s().preview_rows_limit)))
                    .into_any_element()
            }
            PreviewContent::Listing { total, items, archive } => {
                let head = match (archive, total) {
                    (true, n) => i18n::fmt_archive_preview(*n),
                    (false, 0) => i18n::s().empty_folder.to_string(),
                    (false, n) => items_label(*n),
                };
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().flex_none().text_xs().text_color(rgb(t.text_dim)).child(head))
                    .child(
                        div()
                            .id("preview-listing")
                            .flex_1()
                            .min_h_0()
                            .overflow_scroll()
                            .track_scroll(&self.preview_scroll)
                            .flex()
                            .flex_col()
                            .items_start()
                            .children(items.iter().map(|(name, is_dir)| {
                                let icon_path = if *archive { PathBuf::from(name) } else { sel.join(name) };
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .h(px(22.0)).flex_none()
                                    .child(icon_element_sized(&icon_path, *is_dir, 16.0))
                                    .child(div().flex_none().whitespace_nowrap().text_sm().text_color(rgb(t.text)).child(name.clone()))
                            }))
                            .when(items.len() < *total, |d| {
                                d.child(div().text_xs().text_color(rgb(t.text_dim)).child(i18n::fmt_more(total - items.len())))
                            }),
                    )
                    .into_any_element()
            }
            PreviewContent::Media { poster, video, playable, details } => {
                let live = active && *playable && self.media_target() == Some(sel);
                let slot = if *video {
                    div().relative().w_full().flex_1().min_h_0().rounded_md().overflow_hidden().bg(rgb(0x000000))
                        .when_some(poster.clone(), |d, p| {
                            d.child(img(ImageSource::Render(p)).absolute().inset_0().size_full().object_fit(ObjectFit::Contain))
                        })
                } else {
                    div().flex_1().min_h_0().flex().items_center().justify_center().child(match poster.clone() {
                        Some(p) => div().size_full().max_w(px(320.0)).max_h(px(320.0))
                            .child(img(ImageSource::Render(p)).size_full().object_fit(ObjectFit::Contain)).into_any_element(),
                        None => icon_element_sized(sel, false, 128.0),
                    })
                };
                let rows = div().flex_none().flex().flex_col().gap_0p5().text_xs().children(details.iter().map(|(field, value)| {
                    div()
                        .flex()
                        .gap_2()
                        .child(div().flex_none().w(px(84.0)).text_color(rgb(t.text_dim)).child(field.label()))
                        .child(div().flex_1().min_w_0().truncate().text_color(rgb(t.text)).child(if *field == MediaField::Channels { i18n::fmt_channels(value) } else { value.clone() }))
                }));
                let note = (!*playable).then(|| preview_note(i18n::s().media_unplayable));
                let mut col = div().flex_1().min_h_0().flex().flex_col().gap_3().child(slot);
                if live {
                    let path = sel.to_owned();
                    let video = *video;
                    let owner = cx.weak_entity();
                    col = col.child(self.render_media_controls(sel, video, cx))
                        .on_children_prepainted(move |children, window, cx| {
                            // The slot and controls are the first two children, in window coordinates.
                            let clip = window.content_mask().bounds;
                            let slot = children[0].intersect(&clip);
                            let bar = children[1].intersect(&clip);
                            let _ = owner.update(cx, |this, cx| {
                                if slot.is_empty() && bar.is_empty() {
                                    this.media_hide();
                                    return;
                                }
                                if this.media.as_ref().is_none_or(|m| m.path != path) {
                                    this.media = MediaPlayback::new(&path, video);
                                    this.update_media_timer(cx);
                                    if this.media.is_some() {
                                        window.request_animation_frame();
                                    }
                                }
                                if video {
                                    if let (Some(media), Some(ptr)) = (&mut this.media, ns_view_ptr(window)) {
                                        // SAFETY: GPUI owns this NSView for the lifetime of the window.
                                        media.show_video(unsafe { &*ptr.cast::<objc2_app_kit::NSView>() }, slot);
                                    }
                                }
                            });
                        });
                }
                col.children(note).child(rows).into_any_element()
            }
            PreviewContent::Nothing => preview_placeholder(sel, i18n::s().no_preview),
        }
    }

    fn render_media_controls(&self, path: &Path, video: bool, cx: &Context<Self>) -> gpui::Div {
        let t = theme();
        let strings = i18n::s();
        let state = self.media.as_ref().filter(|m| m.path == path).map(|m| m.state)
            .unwrap_or(MediaState { muted: video, playing: video, ..Default::default() });
        let button = |id: &'static str, icon: &'static str, label: &'static str, action, highlighted| {
            let path = path.to_owned();
            div().id(id).flex_none().size(px(26.0)).flex().items_center().justify_center()
                .rounded_md().cursor_pointer().text_color(rgb(t.text))
                .when(highlighted, |d| d.bg(Theme::alpha(t.accent, 0x28)))
                .hover(|d| d.bg(rgb(t.hover))).tooltip(crate::ui_widgets::tip(label)).child(icon)
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    if let Some(media) = this.media.as_mut().filter(|m| m.path == path) {
                        media.act(action);
                        this.update_media_timer(cx);
                        cx.notify();
                    }
                }))
        };
        let time = |label: String| {
            div().flex_none().whitespace_nowrap().font_family("Menlo").text_xs().text_color(rgb(t.text_dim)).child(label)
        };
        let ratio = state.duration_secs.map_or(0.0, |d| (state.current_secs / d).clamp(0.0, 1.0) as f32);
        let track = div().relative().w_full().h(px(4.0)).rounded_full().bg(rgb(t.border_strong))
            .child(div().h_full().w(relative(ratio)).rounded_full().bg(rgb(t.accent)))
            .when(state.duration_secs.is_some(), |d| d.child(
                div().absolute().left(relative(ratio)).ml(px(-4.0)).top(px(-2.0))
                    .size(px(8.0)).rounded_full().bg(rgb(t.accent)),
            ));

        let bounds = std::rc::Rc::new(std::cell::Cell::new(None));
        let measured = bounds.clone();
        let scrubber = div().flex_1().min_w_0().h_full().flex().items_center().child(track)
            .on_children_prepainted(move |children, _, _| measured.set(children.first().copied()))
            .when(state.duration_secs.is_some(), |d| d.cursor_pointer()
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                    this.media_scrub = bounds.get();
                    this.scrub_media(ev.position.x, cx);
                    cx.stop_propagation();
                })));

        div().w_full().flex_none().h(px(44.0)).flex().items_center().px_3().gap_2().rounded_md().bg(rgb(t.surface))
            .child(button("media-play", if state.playing { "⏸" } else { "▶" },
                if state.playing { strings.pause_media } else { strings.play_media }, MediaAction::PlayPause, false))
            .child(time(format_duration(state.current_secs)))
            .child(scrubber)
            .child(time(state.duration_secs.map(format_duration).unwrap_or_else(|| "--:--".into())))
            .child(button("media-mute", if state.muted { "🔇" } else { "🔊" },
                if state.muted { strings.unmute_media } else { strings.mute_media }, MediaAction::ToggleMute, state.muted))
    }

    pub(super) fn scrub_media(&mut self, x: gpui::Pixels, cx: &mut Context<Self>) {
        let (Some(bounds), Some(media)) = (self.media_scrub, &mut self.media) else { return };
        if bounds.size.width > px(0.0) {
            let ratio = f64::from((x - bounds.origin.x) / bounds.size.width);
            if let Some(target) = media.state.scrub_target(ratio) {
                media.act(MediaAction::Seek(target));
                cx.notify();
            }
        }
    }

    fn update_media_timer(&mut self, cx: &mut Context<Self>) {
        if !self.media.as_ref().is_some_and(MediaPlayback::needs_updates) {
            self.media_updates = None;
        } else if self.media_updates.is_none() {
            self.media_updates = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_millis(175)).await;
                    let active = this.update(cx, |this, cx| {
                        let Some(media) = &mut this.media else { return false };
                        if media.sync() {
                            cx.notify();
                        }
                        if media.needs_updates() {
                            return true;
                        }
                        this.media_updates = None;
                        false
                    });
                    if !matches!(active, Ok(true)) {
                        break;
                    }
                }
            }));
        }
    }

    /// AppKit subviews draw above GPUI. Only attach them to an unobstructed local preview.
    pub(super) fn media_target(&self) -> Option<&Path> {
        let overlay = self.fda_prompt
            || self.context_menu.is_some()
            || self.palette_open
            || self.inspector_closed
            || self.confirm_drop_move.is_some()
            || self.confirm_delete.is_some()
            || self.conflict_dialog.is_some()
            || self.info_panel.is_some()
            || self.batch_rename.is_some()
            || self.shortcut_help.is_some()
            || self.server_dialog.is_some()
            || self.sidebar_menu.is_some()
            || self.group_dialog.is_some()
            || self.new_file_dialog.is_some()
            || self.sort_menu.is_some()
            || !self.jobs.is_empty()
            || self.ssh_ask;
        let tab = self.active_tab_opt()?;
        if !prefs().preview || overlay || tab.settings || tab.remote.is_some() || tab.view == ViewMode::Gallery {
            return None;
        }
        tab.anchor.as_deref().filter(|p| media_kind(p).is_some())
    }

    // ----- PDF continuous view -----

    /// Read a PDF's page count / page size in the background (once per mtime).
    fn ensure_pdf_meta(&self, path: PathBuf, cx: &mut Context<Self>) {
        if cached_pdf_meta(&path).is_some() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let p = path.clone();
            let (mtime, meta) = cx
                .background_spawn(async move { (fs::metadata(&p).ok().and_then(|m| m.modified().ok()), pdf_meta(&p)) })
                .await;
            let _ = this.update(cx, |_, cx| {
                PDF_META.with(|m| m.borrow_mut().insert(path, (mtime, meta)));
                cx.notify();
            });
        })
        .detach();
    }

    /// Render one page at `width` px in the background, once.
    fn ensure_pdf_page_at(&self, path: PathBuf, page: usize, width: u32, cx: &mut Context<Self>) {
        let key = (path, page, width);
        if !PDF_INFLIGHT.with(|f| f.borrow_mut().insert(key.clone())) {
            return;
        }
        cx.spawn(async move |this, cx| {
            let k = key.clone();
            let img = cx.background_spawn(async move { render_pdf_page_cg(&k.0, k.1, k.2) }).await;
            PDF_INFLIGHT.with(|f| f.borrow_mut().remove(&key));
            let _ = this.update(cx, |this, cx| {
                if this.inspector_closed { return; }
                if let Some(img) = img {
                    drop_images(cache_pdf_page(key, img), cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// ⌘= / ⌘- / ⌘0: zoom the PDF preview (1.0 = fit width).
    pub(super) fn zoom_pdf(&mut self, step: i32, cx: &mut Context<Self>) {
        const LEVELS: [f32; 9] = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 2.5, 3.0, 4.0];
        let cur = LEVELS.iter().position(|z| (*z - self.pdf_zoom).abs() < 0.01).unwrap_or(2) as i32;
        self.pdf_zoom = if step == 0 { 1.0 } else { LEVELS[(cur + step).clamp(0, LEVELS.len() as i32 - 1) as usize] };
        cx.notify();
    }

    fn jump_pdf_page(&mut self, index: usize, item_height: f32) {
        self.preview_page = index;
        let scroll = &self.pdf_scroll.0.borrow().base_handle;
        let y = (index as f32 * item_height).min(f32::from(scroll.max_offset().height));
        scroll.set_offset(point(scroll.offset().x, px(-y)));
    }

    /// Every page of a PDF in one continuous, lazily rendered scroll, with a
    /// zoom pill (− 100% + Fit) and the current page number.
    fn render_pdf_view(&self, sel: &Path, meta: PdfMeta, cx: &Context<Self>) -> AnyElement {
        let t = theme();
        let measured = PDF_VIEW_W.with(|w| w.get());
        let view_w = if measured > 0.0 { measured } else { self.preview_w };
        let page_w = ((view_w - 20.0) * self.pdf_zoom).max(80.0);
        let page_h = page_w * (meta.h / meta.w) as f32;
        let item_h = page_h + 10.0;
        let width_px = pdf_width_bucket(page_w);
        let scroll = self.pdf_scroll.0.borrow().base_handle.clone();
        let scrolled = -f32::from(scroll.offset().y);
        let max_offset = f32::from(scroll.max_offset().height);
        // At the bottom several short pages can share the same scroll offset.
        // Keep the explicitly chosen page until the user scrolls away.
        let target_offset = (self.preview_page as f32 * item_h).min(max_offset);
        let current = if (target_offset - scrolled).abs() < 1.0 {
            self.preview_page
        } else {
            ((scrolled + item_h * 0.4) / item_h).floor().max(0.0) as usize
        }.min(meta.count.saturating_sub(1));
        let path = sel.to_path_buf();
        let list = uniform_list(
            "pdf-pages",
            meta.count,
            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                range
                    .map(|ix| {
                        let (img, sharp) = cached_pdf_page(&path, ix, width_px);
                        if !sharp {
                            this.ensure_pdf_page_at(path.clone(), ix, width_px, cx);
                        }
                        let page = div()
                            .w(px(page_w))
                            .h(px(page_h))
                            .bg(rgb(0xffffff))
                            .shadow_sm()
                            .when_some(img, |d, img| d.child(img_el(img)));
                        div().w_full().h(px(item_h)).flex().justify_center().pt(px(5.0)).child(page).into_any_element()
                    })
                    .collect()
            }),
        )
        .flex_none().w(px(page_w + 20.0))
        .h_full()
        .track_scroll(self.pdf_scroll.clone());
        let btn = |id: &'static str, label: String| {
            div()
                .id(id)
                .px_1p5()
                .rounded_full()
                .cursor_pointer()
                .text_color(rgba(0xffffffee))
                .hover(|s| s.bg(rgba(0xffffff33)))
                .child(label)
        };
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .rounded_md()
            .bg(Theme::alpha(t.text, 0x10))
            .overflow_hidden()
            // Measure the view so pages lay out at "fit width".
            .child(
                gpui::canvas(move |b, _, _| PDF_VIEW_W.with(|w| w.set(f32::from(b.size.width))), |_, _, _, _| {})
                    .absolute()
                    .size_full(),
            )
            .child(
                div()
                    .id("pdf-hscroll")
                    .size_full()
                    .when(page_w + 20.0 > view_w, |d| d.overflow_x_scroll())
                    .flex()
                    .when(page_w + 20.0 <= view_w, |d| d.justify_center())
                    .child(list),
            )
            .child(
                div().absolute().bottom_2().left_0().right_0().flex().justify_center().child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .px_1()
                        .py_0p5()
                        .rounded_full()
                        .bg(rgba(0x000000b0))
                        .text_xs()
                        .when(meta.count > 1, |d| d.child(btn("pdf-page-prev", "‹".into())
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.jump_pdf_page(current.saturating_sub(1), item_h);
                                cx.notify();
                            }))))
                        .child(div().px_1().text_color(rgba(0xffffffcc)).child(i18n::fmt_page_of(current + 1, meta.count)))
                        .when(meta.count > 1, |d| d.child(btn("pdf-page-next", "›".into())
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.jump_pdf_page((current + 1).min(meta.count - 1), item_h);
                                cx.notify();
                            }))))
                        .child(btn("pdf-zoom-out", "−".into()).on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.zoom_pdf(-1, cx))))
                        .child(div().text_color(rgba(0xffffffdd)).child(format!("{}%", (self.pdf_zoom * 100.0).round())))
                        .child(btn("pdf-zoom-in", "+".into()).on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.zoom_pdf(1, cx))))
                        .child(btn("pdf-zoom-fit", i18n::s().fit.into()).on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.zoom_pdf(0, cx)))),
                ),
            )
            .into_any_element()
    }

    fn pdf_pager(&self, pdf: &Path, page: usize, count: usize, cx: &Context<Self>) -> AnyElement {
        let button = |id, glyph, target: Option<usize>| {
            let path = pdf.to_owned();
            div().id(id).px_2().flex_none().rounded_full().child(glyph)
                .when_some(target, |d, ix| d.cursor_pointer().hover(|s| s.bg(rgba(0xffffff33)))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.preview_page = ix;
                        this.preview_scroll.set_offset(point(px(0.), px(0.)));
                        this.ensure_pdf_page(path.clone(), ix, cx);
                        let next = if ix > page { ix.checked_add(1).filter(|n| *n < count) } else { ix.checked_sub(1) };
                        if let Some(next) = next { this.ensure_pdf_page(path.clone(), next, cx); }
                        cx.notify();
                    })))
                .when(target.is_none(), |d| d.opacity(0.35))
        };
        div().absolute().bottom_2().left_0().right_0().flex().justify_center().child(
            div().flex().items_center().max_w_full().gap_1().px_1().py_0p5()
                .rounded_full().bg(rgba(0x000000aa)).text_xs().text_color(rgb(0xffffff))
                .child(button("preview-prev", "‹", page.checked_sub(1)))
                .child(div().flex_none().child(i18n::fmt_page_of(page + 1, count)))
                .child(button("preview-next", "›", (page + 1 < count).then_some(page + 1)))
        ).into_any_element()
    }

    /// The Information rows (when that feature is on).
    fn render_info_rows(&self, sel: &Path) -> AnyElement {
        let t = theme();
        let Some(info) = lookup_info(sel) else {
            return div().text_xs().text_color(rgb(t.text_dim)).child(i18n::s().loading).into_any_element();
        };
        let mut rows = div().flex().flex_col().gap_1();
        rows = rows.child(info_row(i18n::s().kind, &info.kind(sel)));
        rows = rows.child(info_row(i18n::s().size, &info.size));
        rows = rows.child(info_row(i18n::s().created, &info.created()));
        rows = rows.child(info_row(i18n::s().modified, &info.modified()));
        rows = rows.child(info_row(i18n::s().last_opened, &info.accessed()));
        if let Some(d) = &info.dimensions {
            rows = rows.child(info_row(i18n::s().dimensions, d));
        }
        if let Some(c) = info.color() {
            rows = rows.child(info_row(i18n::s().color_space, c));
        }
        if let Some(s) = info.signature() {
            rows = rows.child(info_row(i18n::s().signature, s));
        }
        rows.into_any_element()
    }

    /// Header + preview + (optional) info, filling the given container.
    pub(super) fn render_preview_stack(&self, pane: usize, sel: &Path, show_preview: bool, cx: &Context<Self>) -> gpui::Div {
        let p = prefs();
        let mut stack = div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_3()
            .child(self.render_preview_header(sel, cx));
        if show_preview {
            stack = stack
                .child(settings_title(i18n::s().preview))
                .child(self.render_preview_body(pane, sel, cx));
        }
        if p.info {
            stack = stack.child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(settings_title(i18n::s().information))
                    .child(self.render_info_rows(sel)),
            );
        }
        stack
    }

    /// The floating "why this name won't work" pill shown over `pane` while an
    /// in-progress rename there has an invalid name.
    pub(super) fn rename_error_pill(&self, pane: usize) -> Option<AnyElement> {
        let r = self.rename.as_ref()?;
        if r.pane != pane {
            return None;
        }
        let msg = self.rename_error()?;
        let t = theme();
        Some(
            div()
                .absolute()
                .bottom(px(16.0))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .bg(Theme::alpha(t.surface, 0xf2))
                        .border_1()
                        .border_color(rgb(RENAME_ERR_COLOR))
                        .shadow_lg()
                        .text_color(rgb(RENAME_ERR_COLOR))
                        .child("⚠")
                        .child(div().text_color(rgb(t.text)).child(msg)),
                )
                .into_any_element(),
        )
    }

    /// The right-hand inspector: preview and/or information for the focused
    /// item, as a resizable pane (drag its left edge). `None` when neither
    /// feature is on, nothing is focused, or the view shows the preview
    /// itself (Gallery, and Column view's preview column).
    pub(super) fn render_inspector(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let p = prefs();
        let tab = self.active_tab_opt()?;
        let view = tab.view;
        let show_preview = p.preview && view != ViewMode::Gallery;
        if self.inspector_closed || (!show_preview && !p.info) || (p.preview && view == ViewMode::Columns) {
            return None;
        }
        let sel = tab.anchor.clone()?;
        let t = theme();
        let dragging = self.preview_drag.is_some();
        Some(
            div()
                .id("inspector")
                .relative()
                .flex_none()
                .w(px(self.preview_w))
                .h_full()
                .flex()
                .flex_col()
                .p_4()
                .bg(rgb(t.sidebar))
                .border_l_1()
                .border_color(rgb(t.border))
                .child(self.render_preview_stack(self.active_pane, &sel, show_preview, cx))
                // Resize grip along the left edge.
                .child(
                    div()
                        .id("inspector-grip")
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(px(-3.0))
                        .w(px(6.0))
                        .cursor(CursorStyle::ResizeLeftRight)
                        .when(dragging, |d| d.bg(Theme::alpha(t.accent, 0x55)))
                        .hover(|d| d.bg(Theme::alpha(t.accent, 0x33)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                                if ev.click_count >= 2 {
                                    this.preview_w = PREVIEW_W_DEFAULT;
                                } else {
                                    this.preview_drag = Some((f32::from(ev.position.x), this.preview_w));
                                }
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Drag the inspector's left edge: wider to the left, within limits.
    pub(super) fn update_preview_drag(&mut self, x: f32, cx: &mut Context<Self>) {
        if let Some((start_x, start_w)) = self.preview_drag {
            self.preview_w = (start_w - (x - start_x)).clamp(260.0, 1100.0);
            cx.notify();
        }
    }
}
