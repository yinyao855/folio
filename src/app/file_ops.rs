use std::collections::{HashMap, HashSet};
use std::{fs, io};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, ClickEvent, ClipboardItem, Context, div, FontWeight, KeyDownEvent, MouseButton,
    prelude::*, px, relative, rgb, Window,
};

use crate::i18n;
use crate::fs_listing::{
    clear_column_cache, dir_total_size, folder_size_lookup, FOLDER_SIZE_PENDING,
    folder_size_store,
};
use crate::fs_ops::{
    archive_extract_command, archive_suffix, ConflictPolicy, FileJob, JobProgress, push_capped,
    Record, rename_excl, rename_no_clobber, reverse_steps, revert_renames, run_transfer_plan,
    transfer_undo_op, TransferItem, TransferKind, trash_path, trash_unchanged, tree_size_count, tree_stamp,
    UndoEntry, UndoOp, unique_child, zip_command,
};
use crate::keymap::{char_byte, next_word_boundary, prev_word_boundary};
use crate::macos::{
    cached_dataless, cloud_busy_count, cloud_fingerprint, cloud_kind, cloud_provider_name,
    CLOUDCTL_DEADLINE, cloudctl_path, collect_cloud_files, fingerprint_diff, icon_element_sized,
    is_finder_recents, pasteboard_change_count, pasteboard_file_paths, removebg_path, run_with_deadline,
};
use crate::model::{
    BatchMode, BatchRename, CloudSync, ConfirmDropMove, ConflictDialog, ConflictEntry,
    format_date, format_size, group_digits, InfoPanel,
    mode_string, path_label, Rename, RENAME_ERR_COLOR, ViewMode,
};
use crate::prefs::prefs;
use crate::preview::{gather_info, INFO_CACHE, PREVIEW_CACHE};
use crate::sftp::{sftp_delete, sftp_rename};
use crate::templates::{
    create_custom_file, create_file_from_bytes, create_file_from_user_template,
    custom_filename_error, NewFileKind,
};
use crate::theme::theme;
use crate::ui_widgets::modal_backdrop;
use super::Folio;

#[derive(Default)]
pub(crate) struct PastePlan {
    pub(crate) ready: Vec<TransferItem>,
    pub(crate) conflicts: Vec<ConflictEntry>,
    pub(crate) skipped_same_dir: usize,
}

pub(crate) fn filter_drop_move_sources(dest_dir: &Path, srcs: Vec<PathBuf>) -> Vec<PathBuf> {
    if !dest_dir.is_dir() {
        return Vec::new();
    }
    srcs.into_iter().filter(|src| src.parent() != Some(dest_dir) && !dest_dir.starts_with(src)).collect()
}

pub(crate) fn plan_paste_items(srcs: &[PathBuf], dest_dir: &Path, kind: TransferKind) -> PastePlan {
    let mut plan = PastePlan::default();
    let mut queued = HashMap::<PathBuf, &Path>::new();
    for src in srcs {
        if dest_dir.starts_with(src) {
            continue;
        }
        let Some(name) = src.file_name() else { continue };
        let dest = dest_dir.join(name);
        let same_dir = src.parent() == Some(dest_dir);
        if same_dir && kind == TransferKind::Move {
            plan.skipped_same_dir += 1;
            continue;
        }
        let policy = if same_dir {
            ConflictPolicy::KeepBoth
        } else {
            let existing = fs::symlink_metadata(&dest).ok();
            let prior = queued.get(&dest);
            if existing.is_some() || prior.is_some() {
                let source = fs::symlink_metadata(src).ok();
                let existing = existing.or_else(|| prior.and_then(|p| fs::symlink_metadata(p).ok()));
                plan.conflicts.push(ConflictEntry {
                    src: src.clone(),
                    dest,
                    src_is_dir: source.as_ref().is_some_and(fs::Metadata::is_dir),
                    src_size: source.as_ref().map(fs::Metadata::len),
                    src_modified: source.and_then(|md| md.modified().ok()),
                    dest_is_dir: existing.as_ref().is_some_and(fs::Metadata::is_dir),
                    dest_size: existing.as_ref().map(fs::Metadata::len),
                    dest_modified: existing.and_then(|md| md.modified().ok()),
                });
                continue;
            }
            ConflictPolicy::Skip
        };
        queued.entry(dest.clone()).or_insert(src);
        plan.ready.push(TransferItem { src: src.clone(), dest, policy });
    }
    // Place exact names before same-folder duplicates pick their suffixes.
    plan.ready.sort_by_key(|item| item.policy == ConflictPolicy::KeepBoth);
    plan
}

pub(crate) fn rename_selection_end(name: &str, is_dir: bool) -> usize {
    if !is_dir {
        if let Some((stem, ext)) = name.rsplit_once('.') {
            if !stem.is_empty() && !ext.is_empty() {
                return stem.chars().count();
            }
        }
    }
    name.chars().count()
}

impl Folio {

    pub(super) fn new_folder(&mut self, pane: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.pane_has_tabs(pane) { return; }
        if self.tab(pane).remote.is_some() {
            self.new_remote_item(pane, true, cx);
            return;
        }
        if self.tab(pane).is_finder_recents() { return; }
        let path = unique_child(&self.tab(pane).current_dir, i18n::s().untitled_folder);
        if fs::create_dir(&path).is_ok() {
            self.push_undo(UndoOp::Created(vec![path.clone()]));
            self.refresh_pane(pane, cx);
            self.reveal_and_rename(pane, path, window, cx);
        }
    }

    pub(super) fn new_file(&mut self, pane: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.new_file_from_template(pane, NewFileKind::Txt, window, cx);
    }

    pub(super) fn new_file_from_template(
        &mut self,
        pane: usize,
        kind: NewFileKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tab(pane).remote.is_some() {
            self.new_remote_item(pane, false, cx);
            return;
        }
        let stem = kind.default_stem().to_string();
        let (ext, bytes) = (kind.ext(), kind.bytes());
        self.create_local_file(pane, true, window, cx, move |dir| {
            create_file_from_bytes(dir, &stem, Some(ext), bytes)
        });
    }

    pub(super) fn new_file_from_user_template(
        &mut self,
        pane: usize,
        template: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.create_local_file(pane, true, window, cx, move |dir| {
            create_file_from_user_template(dir, &template)
        });
    }

    fn create_local_file(
        &mut self,
        pane: usize,
        rename: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
        create: impl FnOnce(&Path) -> io::Result<PathBuf> + Send + 'static,
    ) {
        let tab = self.tab(pane);
        if tab.is_finder_recents() { return; }
        let dir = tab.current_dir.clone();
        let scroll = tab.scroll_handle.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx.background_spawn(async move { create(&dir) }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                let path = match result {
                    Ok(path) => path,
                    Err(err) => {
                        let s = i18n::s();
                        let message = if err.kind() == io::ErrorKind::AlreadyExists {
                            s.name_already_here
                        } else {
                            s.new_file_failed
                        };
                        this.set_notice(message.into(), cx);
                        return;
                    }
                };
                this.push_undo(UndoOp::Created(vec![path.clone()]));
                // A slow copy can outlive the tab or directory that started it.
                let Some(tab) = this.tab_opt(pane) else { return };
                if !Rc::ptr_eq(&tab.scroll_handle.0, &scroll.0)
                    || path.parent() != Some(tab.current_dir.as_path())
                {
                    return;
                }
                let reveal = this.active_pane == pane;
                if reveal {
                    let tab = this.tab_mut(pane);
                    tab.find_query = None;
                    tab.find_results.clear();
                    tab.content_hits = None;
                    tab.content_for = None;
                    tab.pending_reveal = Some(path.clone());
                    tab.revealed_hidden = path.file_name()
                        .filter(|name| name.as_encoded_bytes().starts_with(b"."))
                        .map(|_| path.clone());
                }
                this.refresh_pane(pane, cx);
                if reveal && rename {
                    this.reveal_and_rename(pane, path, window, cx);
                } else if reveal {
                    this.reveal_in_pane(pane, path, cx);
                }
            });
        }).detach();
    }

    pub(super) fn open_new_file_dialog(&mut self, pane: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab(pane).remote.is_some() {
            self.set_notice(i18n::s().new_custom_file_local_only.into(), cx);
            return;
        }
        if self.tab(pane).is_finder_recents() { return; }
        self.active_pane = pane;
        self.rename = None;
        self.new_file_dialog = Some((pane, String::new()));
        self.new_file_name_check = None;
        self.new_file_name_check_task = None;
        self.ime_marked = None;
        window.focus(&self.focus);
        cx.notify();
    }

    pub(super) fn close_new_file_dialog(&mut self, cx: &mut Context<Self>) {
        self.new_file_dialog = None;
        self.new_file_name_check = None;
        self.new_file_name_check_task = None;
        self.ime_marked = None;
        cx.notify();
    }

    pub(super) fn check_new_file_name(&mut self, cx: &mut Context<Self>) {
        self.new_file_name_check = None;
        self.new_file_name_check_task = None;
        let Some((pane, name)) = &self.new_file_dialog else { return };
        if custom_filename_error(name).is_some() {
            return;
        }
        let path = self.tab(*pane).current_dir.join(name);
        self.new_file_name_check_task = Some(cx.spawn(async move |this, cx| {
            let check = cx.background_spawn(async move { fs::symlink_metadata(path) }).await;
            let _ = this.update(cx, |this, cx| {
                let s = i18n::s();
                this.new_file_name_check = Some(match check {
                    Ok(_) => Err(s.name_already_here),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(_) => Err(s.new_name_check_failed),
                });
                cx.notify();
            });
        }));
    }

    pub(super) fn submit_new_file_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ime_marked.is_some() || self.new_file_name_check.is_some_and(|check| check.is_err()) {
            return;
        }
        // Enter can arrive while the lookup is pending. create_new still
        // checks the filename atomically on the worker.
        let Some((pane, name)) = self.new_file_dialog.take_if(|(_, name)| {
            custom_filename_error(name).is_none()
        }) else {
            return;
        };
        self.close_new_file_dialog(cx);
        self.create_local_file(pane, false, window, cx, move |dir| create_custom_file(dir, &name));
    }

    pub(super) fn render_new_file_dialog(&self, cx: &Context<Self>) -> impl IntoElement {
        let t = theme();
        let s = i18n::s();
        let name = self.new_file_dialog.as_ref().map_or("", |(_, name)| name.as_str());
        let error = if name.is_empty() {
            None
        } else {
            custom_filename_error(name).or_else(|| self.new_file_name_check.and_then(Result::err))
        };
        let can_create = self.new_file_name_check == Some(Ok(()))
            && self.ime_marked.is_none();
        let shown = if name.is_empty() {
            s.new_custom_file_placeholder.into()
        } else {
            format!("{name}│")
        };
        let input = div()
            .px_3()
            .py_2()
            .overflow_hidden()
            .rounded_md()
            .bg(rgb(t.bg))
            .border_1()
            .border_color(rgb(if error.is_some() { RENAME_ERR_COLOR } else { t.accent }))
            .text_color(rgb(if name.is_empty() { t.text_dim } else { t.text }))
            .child(div().truncate().child(shown));
        let cancel = div()
            .id("new-file-cancel")
            .px_3()
            .py_1()
            .rounded_md()
            .cursor_pointer()
            .text_color(rgb(t.text))
            .bg(rgb(t.hover))
            .hover(|style| style.bg(rgb(t.selected)))
            .child(s.cancel)
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.close_new_file_dialog(cx)));
        let create = div()
            .id("new-file-create")
            .px_3()
            .py_1()
            .rounded_md()
            .text_color(rgb(if can_create { 0xffffff } else { t.text_dim }))
            .bg(rgb(if can_create { t.accent } else { t.hover }))
            .child(s.create)
            .when(can_create, |button| {
                button.cursor_pointer().on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.submit_new_file_dialog(window, cx);
                }))
            });

        modal_backdrop(cx.listener(|this, _, _, cx| this.close_new_file_dialog(cx))).child(
            div()
                .w(px(380.0))
                .max_w_full()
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
                .child(div().text_color(rgb(t.text)).child(s.new_custom_file_title))
                .child(input)
                .when_some(error, |card, message| {
                    card.child(div().text_color(rgb(RENAME_ERR_COLOR)).child(message))
                })
                .child(div().flex().justify_end().gap_2().child(cancel).child(create)),
        )
    }

    /// Scroll a freshly-created item into view, select it, and open the name
    /// editor so the user can type the real name immediately. Enter with
    /// nothing typed, Escape, or clicking elsewhere keeps the default name.
    fn reveal_and_rename(
        &mut self,
        pane: usize,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reveal_in_pane(pane, path.clone(), cx);
        self.begin_rename(pane, path, window, cx);
    }

    /// Ask to move the current selection (or the focused item) to Trash.
    pub(super) fn request_delete(&mut self, pane: usize, cx: &mut Context<Self>) {
        if !self.pane_has_tabs(pane) { return; }
        let mut paths: Vec<PathBuf> = self.tab(pane).selection.iter().cloned().collect();
        if paths.is_empty() {
            if let Some(a) = self.tab(pane).anchor.clone() {
                paths.push(a);
            }
        }
        if paths.is_empty() {
            return;
        }
        paths.sort();
        self.confirm_delete = Some((pane, paths));
        self.delete_permanent = false;
        cx.notify();
    }

    /// Carry out a confirmed delete: Trash locally, or permanently remove on a
    /// remote server (no Trash exists there).
    pub(super) fn perform_delete(&mut self, cx: &mut Context<Self>) {
        if let Some((pane, paths)) = self.confirm_delete.take() {
            {
                let tab = self.tab_mut(pane);
                tab.selection.clear();
                tab.anchor = None;
            }
            if let Some(server) = self.tab(pane).remote.clone() {
                let use_system = prefs().ssh_use_system;
                let remote_paths: Vec<String> =
                    paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
                self.run_remote(
                    pane,
                    move || {
                        for rp in &remote_paths {
                            sftp_delete(&server, rp, use_system)?;
                        }
                        Ok(())
                    },
                    cx,
                );
            } else if std::mem::take(&mut self.delete_permanent) {
                // ⌥⌘⌫: gone for good (the dialog said so) — no Trash, no undo.
                let mut failed = 0;
                for p in &paths {
                    let r = if fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()) {
                        fs::remove_dir_all(p)
                    } else {
                        fs::remove_file(p)
                    };
                    failed += usize::from(r.is_err());
                }
                if failed > 0 {
                    self.remote_error = Some(i18n::fmt_delete_failed(failed));
                }
                self.refresh_pane(pane, cx);
            } else {
                self.trash_items(pane, &paths, cx);
            }
        }
        cx.notify();
    }

    /// Move local items to the Trash, remembering where each went so ⌘Z can
    /// put them back.
    pub(super) fn trash_items(&mut self, pane: usize, paths: &[PathBuf], cx: &mut Context<Self>) {
        let moved: Vec<(PathBuf, PathBuf)> = paths
            .iter()
            .filter_map(|p| trash_path(p).map(|t| (p.clone(), t)))
            .collect();
        if moved.is_empty() {
            return;
        }
        if moved.iter().all(|(_, t)| !t.as_os_str().is_empty()) {
            self.push_undo(UndoOp::Trashed(moved));
        }
        self.refresh_pane(pane, cx);
    }

    /// Re-read every pane's directory (after a move that may affect two panes).
    pub(super) fn refresh_all_panes(&mut self, cx: &mut Context<Self>) {
        clear_column_cache();
        for p in 0..self.panes.len() {
            self.reload_pane(p, cx);
        }
    }

    /// Move `srcs` into `dest_dir` (drag-and-drop between folders/panes, or
    /// "Move to Other Pane") as one undoable background job. Skips items
    /// already there, a folder into itself/its own descendant, and anything
    /// whose name is taken in the destination (never clobbers).
    pub(super) fn move_items(&mut self, dest_dir: PathBuf, srcs: Vec<PathBuf>, cx: &mut Context<Self>) {
        if is_finder_recents(&dest_dir) { return; }
        let pairs: Vec<(PathBuf, PathBuf)> = filter_drop_move_sources(&dest_dir, srcs)
            .into_iter()
            .filter_map(|src| {
                let dest = dest_dir.join(src.file_name()?);
                (fs::symlink_metadata(&dest).is_err()).then_some((src, dest))
            })
            .collect();
        if pairs.is_empty() {
            return;
        }
        let label = i18n::fmt_transfer_label(true, pairs.len(), &path_label(&dest_dir));
        self.start_transfer(pairs, TransferKind::Move, ConflictPolicy::Skip, label, Record::Fresh, cx);
    }

    /// Copy `srcs` into `dest_dir` as one undoable background job; a taken
    /// name gets a Finder-style " 2" suffix instead of overwriting (picked
    /// atomically at publish time, so same-named sources in one batch and
    /// racing writers can't collide).
    pub(super) fn copy_items(&mut self, dest_dir: PathBuf, srcs: Vec<PathBuf>, cx: &mut Context<Self>) {
        if is_finder_recents(&dest_dir) { return; }
        let pairs: Vec<(PathBuf, PathBuf)> = srcs
            .into_iter()
            .filter(|src| !dest_dir.starts_with(src))
            .filter_map(|src| {
                let dest = dest_dir.join(src.file_name()?);
                Some((src, dest))
            })
            .collect();
        if pairs.is_empty() {
            return;
        }
        let label = i18n::fmt_transfer_label(false, pairs.len(), &path_label(&dest_dir));
        self.start_transfer(pairs, TransferKind::Copy, ConflictPolicy::KeepBoth, label, Record::Fresh, cx);
    }

    fn begin_file_job(&mut self, label: String, cx: &mut Context<Self>) -> (u64, Arc<JobProgress>) {
        let prog = Arc::new(JobProgress::default());
        self.next_job_id += 1;
        let id = self.next_job_id;
        let was_idle = self.jobs.is_empty();
        self.jobs.push(FileJob { id, label, started: Instant::now(), prog: prog.clone() });
        if was_idle {
            cx.spawn(async move |this, cx| loop {
                cx.background_executor().timer(Duration::from_millis(150)).await;
                let running = this.update(cx, |this, cx| {
                    cx.notify();
                    !this.jobs.is_empty()
                });
                if !matches!(running, Ok(true)) { break; }
            }).detach();
        }
        (id, prog)
    }

    /// Run a copy/move off the main thread. The progress panel shows it once
    /// it has taken longer than a blink; when it finishes the panes reload and
    /// the completed part lands on the undo (or, per `record`, redo) stack.
    fn start_transfer(
        &mut self,
        pairs: Vec<(PathBuf, PathBuf)>,
        kind: TransferKind,
        policy: ConflictPolicy,
        label: String,
        record: Record,
        cx: &mut Context<Self>,
    ) {
        let items = pairs.into_iter().map(|(src, dest)| TransferItem { src, dest, policy }).collect();
        self.start_transfer_job(items, kind, label, record, None, cx);
    }

    fn start_transfer_plan(
        &mut self,
        _pane: usize,
        dest_dir: PathBuf,
        items: Vec<TransferItem>,
        kind: TransferKind,
        label: String,
        record: Record,
        cx: &mut Context<Self>,
    ) {
        self.start_transfer_job(items, kind, label, record, Some(dest_dir), cx);
    }

    fn start_transfer_job(
        &mut self,
        items: Vec<TransferItem>,
        kind: TransferKind,
        label: String,
        record: Record,
        select_in: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let (id, prog) = self.begin_file_job(label, cx);
        cx.spawn(async move |this, cx| {
            let as_placed = matches!(record, Record::Revert { as_placed: true, .. });
            let out = cx
                .background_spawn(async move {
                    let mut out = run_transfer_plan(&items, kind, &prog);
                    if as_placed {
                        for p in &mut out.placed {
                            p.stamp.get_or_insert_with(|| tree_stamp(&p.dest));
                        }
                    }
                    out
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.jobs.retain(|j| j.id != id);
                if !out.placed.is_empty() {
                    if let Some(dest_dir) = select_in {
                        let placed_paths: Vec<_> = out.placed.iter().map(|p| p.dest.clone()).collect();
                        for pane in &mut this.panes {
                            let Some(tab) = pane.tabs.get_mut(pane.active) else { continue };
                            if !tab.settings && tab.remote.is_none() && tab.current_dir == dest_dir {
                                tab.pending_select = Some(placed_paths.clone());
                            }
                        }
                    }
                    let n = out.placed.len();
                    let op = transfer_undo_op(kind, out.placed, as_placed);
                    match record {
                        Record::Fresh => {
                            let label = match kind {
                                TransferKind::Copy => i18n::fmt_copy_of(n),
                                TransferKind::Move => i18n::fmt_move_of(n),
                            };
                            this.push_entry(UndoEntry { label, op }, true);
                        }
                        Record::Revert { label, to_redo, .. } => this.record_inverse(UndoEntry { label, op }, to_redo),
                    }
                }
                if let Some(e) = out.err {
                    this.remote_error = Some(e);
                }
                this.refresh_all_panes(cx);
            });
        })
        .detach();
    }

    // ----- Get Info -----

    /// Open the Get Info card for `path`. Cheap facts show at once; a folder's
    /// total size and item count are summed in the background.
    pub(super) fn open_get_info(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.close_context_menu(cx);
        let md = fs::symlink_metadata(&path).ok();
        let is_dir = md.as_ref().is_some_and(|m| m.is_dir());
        let perms = md.as_ref().map(|m| {
            use std::os::unix::fs::PermissionsExt;
            mode_string(m.permissions().mode(), is_dir)
        });
        self.info_panel = Some(InfoPanel {
            path: path.clone(),
            is_dir,
            info: gather_info(&path),
            perms: perms.unwrap_or_default(),
            owner: String::new(),
            total: if is_dir { None } else { md.as_ref().map(|m| (m.len(), 1)) },
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let p = path.clone();
            let (owner, total) = cx
                .background_spawn(async move {
                    let owner = Command::new("stat")
                        .args(["-f", "%Su (%Sg)"])
                        .arg(&p)
                        .output()
                        .ok()
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                        .unwrap_or_default();
                    (owner, is_dir.then(|| tree_size_count(&p)))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(ip) = this.info_panel.as_mut().filter(|ip| ip.path == path) {
                    ip.owner = owner;
                    if total.is_some() {
                        ip.total = total;
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn render_info_panel(&self, cx: &Context<Self>) -> impl IntoElement {
        let t = theme();
        let ip = self.info_panel.as_ref().expect("only when open");
        let name = path_label(&ip.path);
        let size = match ip.total {
            Some((bytes, _)) if !ip.is_dir => i18n::fmt_exact_size(&format_size(false, bytes), &group_digits(bytes)),
            Some((bytes, items)) => i18n::fmt_size_on_disk(&format_size(false, bytes), items as usize),
            None => i18n::s().calculating.to_string(),
        };
        let row = |label: &str, value: String| {
            div()
                .flex()
                .gap_3()
                .child(div().flex_none().w(px(84.0)).text_color(rgb(t.text_dim)).child(label.to_string()))
                .child(div().flex_1().min_w_0().text_color(rgb(t.text)).child(value))
        };
        let mut rows = div()
            .flex()
            .flex_col()
            .gap_1p5()
            .text_xs()
            .child(row(i18n::s().kind, ip.info.kind(&ip.path)))
            .child(row(i18n::s().size, size))
            .child(row(i18n::s().where_label, ip.path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()))
            .child(row(i18n::s().created, ip.info.created()))
            .child(row(i18n::s().modified, ip.info.modified()))
            .child(row(i18n::s().last_opened, ip.info.accessed()));
        if let Some(d) = &ip.info.dimensions {
            rows = rows.child(row(i18n::s().dimensions, d.clone()));
        }
        if let Some(c) = ip.info.color() {
            rows = rows.child(row(i18n::s().color_space, c.to_owned()));
        }
        if let Some(sig) = ip.info.signature() {
            rows = rows.child(row(i18n::s().signature, sig.to_owned()));
        }
        rows = rows
            .child(row(i18n::s().owner, if ip.owner.is_empty() { "…".into() } else { ip.owner.clone() }))
            .child(row(i18n::s().permissions, ip.perms.clone()));

        let button = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .px_3()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .text_xs()
                .text_color(rgb(t.text))
                .bg(rgb(t.hover))
                .hover(|s| s.bg(rgb(t.selected)))
                .child(label)
        };
        let copy_path = ip.path.clone();
        let reveal = ip.path.clone();
        modal_backdrop(cx.listener(|this, _, _, cx| {
            this.info_panel = None;
            cx.notify();
        }))
        .child(
            div()
                .w(px(420.0))
                .flex()
                .flex_col()
                .gap_4()
                .p_5()
                .rounded_lg()
                .bg(rgb(t.surface))
                .border_1()
                .border_color(rgb(t.border_strong))
                .shadow_lg()
                .on_mouse_down(MouseButton::Left, |_, _, cx: &mut App| cx.stop_propagation())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(icon_element_sized(&ip.path, ip.is_dir, 48.0))
                        .child(div().flex_1().min_w_0().text_color(rgb(t.text)).child(name)),
                )
                .child(rows)
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .child(button("info-copy", i18n::s().copy_path).on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_path.to_string_lossy().into_owned()));
                            this.set_notice(i18n::s().path_copied.into(), cx);
                        })))
                        .child(button("info-reveal", i18n::s().reveal_in_finder).on_click(move |_, _, _| {
                            let _ = Command::new("open").arg("-R").arg(&reveal).spawn();
                        }))
                        .child(button("info-close", i18n::s().done).on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.info_panel = None;
                            cx.notify();
                        }))),
                ),
        )
    }

    // ----- Batch rename -----

    pub(super) fn open_batch_rename(&mut self, pane: usize, targets: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        self.close_context_menu(cx);
        // A single item is just an inline rename.
        if targets.len() == 1 {
            let p = targets[0].clone();
            self.begin_rename(pane, p, window, cx);
            return;
        }
        self.batch_rename = Some(BatchRename {
            pane,
            targets,
            mode: BatchMode::Replace,
            a: String::new(),
            b: String::new(),
            field: 0,
            after: true,
        });
        window.focus(&self.focus);
        cx.notify();
    }

    pub(super) fn handle_batch_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let cmd = ks.modifiers.platform;
        let Some(br) = self.batch_rename.as_mut() else { return };
        let fields = br.mode.field_count();
        match ks.key.as_str() {
            "escape" => self.batch_rename = None,
            "enter" => {
                self.apply_batch_rename(cx);
                return;
            }
            "tab" => br.field = (br.field + 1) % fields,
            "backspace" => {
                br.field_mut().pop();
            }
            "v" if cmd => {
                if let Some(t) = cx.read_from_clipboard().and_then(|i| i.text()) {
                    br.field_mut().push_str(t.lines().next().unwrap_or(""));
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
        cx.notify();
    }

    /// Rename every target per the dialog, as one undoable step. Refuses (and
    /// keeps the dialog open) if any new name is invalid or collides.
    fn apply_batch_rename(&mut self, cx: &mut Context<Self>) {
        let Some(br) = self.batch_rename.as_ref() else { return };
        let plan = br.plan();
        if plan.iter().any(|(_, _, problem)| problem.is_some()) {
            cx.notify();
            return;
        }
        let pane = br.pane;
        let moves: Vec<(PathBuf, PathBuf)> = plan
            .into_iter()
            .filter(|(from, to, _)| from != to)
            .map(|(from, to, _)| (from, to))
            .collect();
        self.batch_rename = None;
        // Two passes via temporary names, so swaps/cycles ("a"→"b", "b"→"a")
        // can't trip over each other.
        let mut staged: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::new();
        for (i, (from, to)) in moves.iter().enumerate() {
            let tmp = from.with_file_name(format!(".folio-rename-{}-{i}", std::process::id()));
            if rename_excl(from, &tmp).is_ok() {
                staged.push((from.clone(), tmp, to.clone()));
            }
        }
        let mut done = Vec::new();
        for (from, tmp, to) in staged {
            if rename_excl(&tmp, &to).is_ok() {
                done.push((from, to));
            } else {
                let _ = rename_excl(&tmp, &from);
            }
        }
        if !done.is_empty() {
            let tab = self.tab_mut(pane);
            for (from, to) in &done {
                if tab.selection.remove(from) {
                    tab.selection.insert(to.clone());
                }
            }
            let n = done.len();
            self.push_undo(UndoOp::Renamed(done));
            self.set_notice(i18n::fmt_renamed(n), cx);
        }
        self.refresh_pane(pane, cx);
    }

    pub(super) fn render_batch_rename(&self, cx: &Context<Self>) -> impl IntoElement {
        let t = theme();
        let br = self.batch_rename.as_ref().expect("only when open");
        let plan = br.plan();
        let blocked = plan.iter().any(|(_, _, p)| p.is_some());

        let mode_tab = |mode: BatchMode| {
            let on = br.mode == mode;
            div()
                .id(("batch-mode", mode as usize))
                .px_3()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .text_xs()
                .text_color(rgb(if on { t.text } else { t.text_dim }))
                .when(on, |s| s.bg(rgb(t.selected)))
                .hover(|s| s.text_color(rgb(t.text)))
                .child(mode.label())
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    if let Some(br) = this.batch_rename.as_mut() {
                        br.mode = mode;
                        br.field = 0;
                    }
                    cx.notify();
                }))
        };
        let field = |ix: usize, label: &'static str, value: &str| {
            let focused = br.field == ix;
            div()
                .id(("batch-field", ix))
                .flex()
                .items_center()
                .gap_3()
                .text_xs()
                .child(div().flex_none().w(px(80.0)).text_color(rgb(t.text_dim)).child(label))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h(px(24.0))
                        .px_2()
                        .flex()
                        .items_center()
                        .rounded_md()
                        .bg(rgb(t.bg))
                        .border_1()
                        .border_color(rgb(if focused { t.accent } else { t.border_strong }))
                        .text_color(rgb(t.text))
                        .child(value.to_string())
                        .when(focused, |s| s.child(div().flex_none().w(px(1.5)).h(px(14.0)).bg(rgb(t.text)))),
                )
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    if let Some(br) = this.batch_rename.as_mut() {
                        br.field = ix;
                    }
                    cx.notify();
                }))
        };
        let fields = match br.mode {
            BatchMode::Replace => div()
                .flex()
                .flex_col()
                .gap_2()
                .child(field(0, i18n::s().find, &br.a))
                .child(field(1, i18n::s().replace_with, &br.b)),
            BatchMode::Add => {
                let after = br.after;
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(field(0, i18n::s().text, &br.a))
                    .child(
                        div()
                            .id("batch-where")
                            .flex()
                            .gap_3()
                            .text_xs()
                            .child(div().flex_none().w(px(80.0)).text_color(rgb(t.text_dim)).child(i18n::s().where_label))
                            .child(
                                div()
                                    .cursor_pointer()
                                    .text_color(rgb(t.accent))
                                    .child(if after { i18n::s().after_name } else { i18n::s().before_name }),
                            )
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                if let Some(br) = this.batch_rename.as_mut() {
                                    br.after = !br.after;
                                }
                                cx.notify();
                            })),
                    )
            }
            BatchMode::Number => div()
                .flex()
                .flex_col()
                .gap_2()
                .child(field(0, i18n::s().name, &br.a))
                .child(field(1, i18n::s().start_at, &br.b)),
        };

        let mut preview = div().flex().flex_col().gap_0p5().text_xs();
        for (from, to, problem) in plan.iter().take(8) {
            let bad = problem.is_some();
            preview = preview.child(
                div()
                    .flex()
                    .gap_2()
                    .child(div().flex_1().min_w_0().truncate().text_color(rgb(t.text_dim)).child(path_label(from)))
                    .child(div().flex_none().text_color(rgb(t.text_dim)).child("→"))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(rgb(if bad { RENAME_ERR_COLOR } else { t.text }))
                            .child(problem.map(String::from).unwrap_or_else(|| path_label(to))),
                    ),
            );
        }
        if plan.len() > 8 {
            preview = preview.child(div().text_color(rgb(t.text_dim)).child(i18n::fmt_more(plan.len() - 8)));
        }

        let n = br.targets.len();
        let changed = plan.iter().filter(|(from, to, problem)| from != to && problem.is_none()).count();
        modal_backdrop(cx.listener(|this, _, _, cx| {
            this.batch_rename = None;
            cx.notify();
        }))
        .child(
            div()
                .w(px(480.0))
                .flex()
                .flex_col()
                .gap_4()
                .p_5()
                .rounded_lg()
                .bg(rgb(t.surface))
                .border_1()
                .border_color(rgb(t.border_strong))
                .shadow_lg()
                .on_mouse_down(MouseButton::Left, |_, _, cx: &mut App| cx.stop_propagation())
                .child(div().text_color(rgb(t.text)).child(i18n::fmt_batch_rename_title(n)))
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .child(mode_tab(BatchMode::Replace))
                        .child(mode_tab(BatchMode::Add))
                        .child(mode_tab(BatchMode::Number)),
                )
                .child(fields)
                .child(div().text_xs().text_color(rgb(t.text_dim)).child(i18n::fmt_batch_preview_count(changed, n)))
                .child(preview)
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .child(
                            div()
                                .id("batch-cancel")
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .cursor_pointer()
                                .text_color(rgb(t.text))
                                .bg(rgb(t.hover))
                                .hover(|s| s.bg(rgb(t.selected)))
                                .child(i18n::s().cancel)
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.batch_rename = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .id("batch-apply")
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .cursor_pointer()
                                .text_color(rgb(0xffffff))
                                .bg(rgb(t.accent))
                                .when(blocked, |s| s.opacity(0.5))
                                .child(i18n::s().rename)
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.apply_batch_rename(cx);
                                })),
                        ),
                ),
        )
    }

    /// Record a fresh user action (drops anything redoable). New items are
    /// fingerprinted now, so undo won't trash them once they've been edited.
    fn push_undo(&mut self, op: UndoOp) {
        let label = op.label();
        let op = match op {
            UndoOp::Created(paths) => UndoOp::Placed(
                paths
                    .into_iter()
                    .map(|p| {
                        let s = tree_stamp(&p);
                        (p, Some(s))
                    })
                    .collect(),
            ),
            op => op,
        };
        self.push_entry(UndoEntry { label, op }, true);
    }

    fn push_entry(&mut self, entry: UndoEntry, fresh: bool) {
        self.index_dirty = true; // files changed: refresh the palette index soon
        if fresh {
            self.redo_stack.clear();
        }
        push_capped(&mut self.undo_stack, entry);
    }

    /// File an undo's inverse for redo, or a redo's back for undo.
    fn record_inverse(&mut self, entry: UndoEntry, to_redo: bool) {
        push_capped(if to_redo { &mut self.redo_stack } else { &mut self.undo_stack }, entry);
    }

    /// ⌘Z: reverse the most recent file operation, if everything it touched
    /// is still where it left it (otherwise say why and leave it alone).
    pub(super) fn undo_last(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.undo_stack.pop() else {
            self.set_notice(i18n::s().nothing_to_undo.into(), cx);
            return;
        };
        self.revert(entry, true, cx);
    }

    /// ⇧⌘Z: redo the most recently undone file operation.
    pub(super) fn redo_last(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.redo_stack.pop() else {
            self.set_notice(i18n::s().nothing_to_redo.into(), cx);
            return;
        };
        self.revert(entry, false, cx);
    }

    /// Carry out `entry`'s reversal; its own inverse goes on the redo stack
    /// (`to_redo`: this is an undo) or back on the undo stack (a redo).
    fn revert(&mut self, entry: UndoEntry, to_redo: bool, cx: &mut Context<Self>) {
        let undo = to_redo;
        let UndoEntry { label, op } = entry;
        let gone = |p: &Path| fs::symlink_metadata(p).is_err();
        let from_trash = matches!(op, UndoOp::Trashed(_));
        match op {
            UndoOp::Steps(steps) => {
                let (id, prog) = self.begin_file_job(i18n::fmt_reverting(undo, &label), cx);
                cx.spawn(async move |this, cx| {
                    let (inverse, err) = cx.background_spawn(async move { reverse_steps(steps, &prog) }).await;
                    let _ = this.update(cx, |this, cx| {
                        this.jobs.retain(|j| j.id != id);
                        if !inverse.is_empty() {
                            this.record_inverse(UndoEntry { label: label.clone(), op: UndoOp::Steps(inverse) }, to_redo);
                        }
                        this.set_notice(err.unwrap_or_else(|| i18n::fmt_reverted(undo, &label, 0)), cx);
                        this.refresh_all_panes(cx);
                    });
                }).detach();
                return;
            }
            UndoOp::Created(paths) => {
                let op = UndoOp::Placed(paths.into_iter().map(|p| (p, None)).collect());
                return self.revert(UndoEntry { label, op }, to_redo, cx);
            }
            UndoOp::Placed(items) => {
                let (trashed, changed) = trash_unchanged(items);
                let any = !trashed.is_empty();
                if any {
                    self.record_inverse(UndoEntry { label: label.clone(), op: UndoOp::Trashed(trashed) }, to_redo);
                }
                let note = match (any, changed.len()) {
                    (_, 0) => i18n::fmt_reverted(undo, &label, 0),
                    (false, _) => i18n::fmt_revert_failed(undo, &label, i18n::RevertFailure::Changed),
                    (true, n) => i18n::fmt_reverted(undo, &label, n),
                };
                self.set_notice(note, cx);
                self.refresh_all_panes(cx);
                return;
            }
            UndoOp::Moved(pairs) | UndoOp::Trashed(pairs) => {
                // Move each item back from where it went; skip any that moved
                // on since or whose original spot has been taken.
                let back: Vec<(PathBuf, PathBuf)> = pairs
                    .into_iter()
                    .filter(|(orig, now)| !gone(now) && gone(orig))
                    .map(|(orig, now)| (now, orig))
                    .collect();
                if back.is_empty() {
                    self.set_notice(i18n::fmt_revert_failed(undo, &label, i18n::RevertFailure::Moved), cx);
                    return;
                }
                let record = Record::Revert { label: label.clone(), to_redo, as_placed: from_trash };
                self.start_transfer(back, TransferKind::Move, ConflictPolicy::Skip, i18n::fmt_reverting(undo, &label), record, cx);
            }
            UndoOp::Renamed(pairs) => {
                let done = revert_renames(&pairs);
                if done.is_empty() {
                    self.set_notice(i18n::fmt_revert_failed(undo, &label, i18n::RevertFailure::Other), cx);
                    return;
                }
                let inverse = UndoOp::Renamed(done.into_iter().map(|(from, to)| (to, from)).collect());
                self.record_inverse(UndoEntry { label: label.clone(), op: inverse }, to_redo);
            }
        }
        self.set_notice(i18n::fmt_reverted(undo, &label, 0), cx);
        self.refresh_all_panes(cx);
    }

    /// Floating panel (bottom-right) listing copies/moves that have run for
    /// more than a moment: label, bar, bytes, and a cancel button.
    pub(super) fn render_jobs_panel(&self) -> Option<AnyElement> {
        let t = theme();
        let visible: Vec<&FileJob> = self
            .jobs
            .iter()
            .filter(|j| j.started.elapsed() >= Duration::from_millis(500))
            .collect();
        if visible.is_empty() {
            return None;
        }
        let mut panel = div()
            .absolute()
            .bottom(px(16.0))
            .right(px(16.0))
            .w(px(340.0))
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded_lg()
            .bg(rgb(t.surface))
            .border_1()
            .border_color(rgb(t.border_strong))
            .shadow_lg()
            .text_xs()
            .text_color(rgb(t.text));
        for j in visible {
            let total = j.prog.total.load(Ordering::Relaxed);
            let done = j.prog.done.load(Ordering::Relaxed).min(total);
            let frac = if total > 0 { done as f32 / total as f32 } else { 0.0 };
            let detail = if total > 0 {
                i18n::fmt_progress(&format_size(false, done), &format_size(false, total))
            } else {
                i18n::s().preparing.to_string()
            };
            let prog = j.prog.clone();
            panel = panel.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().flex_1().min_w_0().truncate().child(j.label.clone()))
                            .child(
                                div()
                                    .id(("job-cancel", j.id as usize))
                                    .flex_none()
                                    .px_1()
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .text_color(rgb(t.text_dim))
                                    .hover(|s| s.bg(rgb(t.hover)).text_color(rgb(t.text)))
                                    .child("✕")
                                    .on_click(move |_, _, _| prog.cancel.store(true, Ordering::Relaxed)),
                            ),
                    )
                    .child(
                        div()
                            .h(px(4.0))
                            .w_full()
                            .rounded_full()
                            .bg(rgb(t.border))
                            .child(div().h_full().w(relative(frac)).rounded_full().bg(rgb(t.accent))),
                    )
                    .child(div().text_color(rgb(t.text_dim)).child(detail)),
            );
        }
        Some(panel.into_any_element())
    }

    /// Handle files dropped onto `dest_dir` in `pane`: upload to the server when
    /// the pane is remote, otherwise move locally. Dropped `ExternalPaths` are
    /// always local (from Finder or another pane), so remote = upload.
    pub(crate) fn drop_files(&mut self, pane: usize, dest_dir: PathBuf, srcs: Vec<PathBuf>, cx: &mut Context<Self>) {
        crate::model::clear_drag_flags();
        self.drop_hover = None;
        let Some(tab) = self.tab_opt(pane) else { return };
        if tab.remote.is_some() {
            let locals: Vec<PathBuf> = srcs.into_iter().filter(|p| p.exists()).collect();
            if !locals.is_empty() {
                self.upload_to_remote(pane, dest_dir, locals, cx);
            }
        } else if !is_finder_recents(&dest_dir) {
            let srcs = filter_drop_move_sources(&dest_dir, srcs);
            if !srcs.is_empty() {
                self.confirm_drop_move = Some(ConfirmDropMove { pane, dest_dir, srcs });
                cx.notify();
            }
        }
    }

    pub(super) fn confirm_drop_move_proceed(&mut self, cx: &mut Context<Self>) {
        if let Some(drop) = self.confirm_drop_move.take() {
            self.plan_transfer(drop.pane, drop.dest_dir, drop.srcs, TransferKind::Move, false, cx);
            cx.notify();
        }
    }

    pub(super) fn render_confirm_drop_move(&self, cx: &Context<Self>) -> impl IntoElement {
        let drop = self.confirm_drop_move.as_ref().expect("only when open");
        let s = i18n::s();
        let t = theme();
        let button = |id, label: &'static str| div().id(id).px_3().py_1().rounded_md().cursor_pointer().child(label);
        modal_backdrop(cx.listener(|this, _, _, cx| { this.confirm_drop_move = None; cx.notify(); }))
            .child(div().w(px(440.0)).max_w_full().p_5().rounded_lg().shadow_lg()
                .bg(rgb(t.surface)).text_color(rgb(t.text)).flex().flex_col().gap_3()
                .on_mouse_down(MouseButton::Left, |_, _, cx: &mut App| cx.stop_propagation())
                .child(div().font_weight(FontWeight::SEMIBOLD).child(s.confirm_drop_title))
                .child(div().id("drop-sources").max_h(px(180.0)).overflow_y_scroll()
                    .children(drop.srcs.iter().map(|p| div().child(path_label(p)))))
                .child(div().text_xs().text_color(rgb(t.text_muted)).child(s.move_destination))
                .child(drop.dest_dir.display().to_string())
                .child(div().flex().justify_end().gap_2()
                    .child(button("drop-cancel", s.cancel_move).bg(rgb(t.hover))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| { this.confirm_drop_move = None; cx.notify(); })))
                    .child(button("drop-confirm", s.confirm_move).bg(rgb(t.selected))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.confirm_drop_move_proceed(cx)))) ))
    }

    // ----- inline rename -----

    /// Begin renaming `path`: the row's name becomes an editable field.
    pub(super) fn begin_rename(&mut self, pane: usize, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.active_pane = pane;
        let text = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let tab = self.tab(pane);
        let is_dir = if tab.remote.is_some() {
            tab.entries.iter().any(|entry| entry.name == text && entry.is_dir)
        } else {
            fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir())
        };
        let end = rename_selection_end(&text, is_dir);
        self.rename = Some(Rename {
            pane,
            path,
            text,
            cursor: end,
            anchor: if end > 0 { Some(0) } else { None },
        });
        window.focus(&self.focus);
        cx.notify();
    }

    /// Why the current rename text can't be committed (`None` = it can).
    /// Shown live under the pane and blocks Enter while present.
    pub(super) fn rename_error(&self) -> Option<&'static str> {
        let r = self.rename.as_ref()?;
        let name = r.text.trim();
        if name.is_empty() {
            return None; // Enter on an empty name just cancels, like Finder
        }
        if name.contains('/') {
            return Some(i18n::s().name_no_slash);
        }
        if name.contains(':') {
            return Some(i18n::s().name_no_colon);
        }
        if name == "." || name == ".." {
            return Some(i18n::s().name_reserved);
        }
        if name.len() > 255 {
            return Some(i18n::s().name_too_long);
        }
        let current = r.path.file_name().map(|n| n.to_string_lossy().into_owned());
        // Renaming to itself (or a case-only variant on this case-insensitive
        // filesystem) is fine; anything else that exists is taken.
        let same = current
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case(name));
        if !same && r.path.parent().is_some_and(|p| p.join(name).exists()) {
            return Some(i18n::s().name_already_here);
        }
        None
    }

    /// Commit the in-progress rename (Enter), renaming the file on disk.
    fn commit_rename(&mut self, cx: &mut Context<Self>) {
        // An invalid name keeps the field open with the error showing — Enter
        // shouldn't silently discard the edit. Escape still cancels.
        if self.rename.is_some() && self.rename_error().is_some() {
            cx.notify();
            return;
        }
        if let Some(r) = self.rename.take() {
            let new = r.text.trim();
            if !new.is_empty() {
                if let Some(parent) = r.path.parent() {
                    let dest = parent.join(new);
                    if dest == r.path {
                        cx.notify();
                        return;
                    }
                    // Remote rename runs over SFTP on a background thread.
                    if let Some(server) = self.tab(r.pane).remote.clone() {
                        let use_system = prefs().ssh_use_system;
                        let from = r.path.to_string_lossy().into_owned();
                        let to = dest.to_string_lossy().into_owned();
                        let pane = r.pane;
                        self.run_remote(
                            pane,
                            move || sftp_rename(&server, &from, &to, use_system),
                            cx,
                        );
                        cx.notify();
                        return;
                    }
                    // Never clobbers; case-only renames (legal even though the
                    // destination "exists" on case-insensitive APFS) are staged.
                    if rename_no_clobber(&r.path, &dest).is_ok() {
                        self.push_undo(UndoOp::Renamed(vec![(r.path.clone(), dest.clone())]));
                        let tab = self.tab_mut(r.pane);
                        if tab.selection.remove(&r.path) {
                            tab.selection.insert(dest.clone());
                        }
                        if tab.anchor.as_deref() == Some(r.path.as_path()) {
                            tab.anchor = Some(dest);
                        }
                        self.refresh_pane(r.pane, cx);
                    }
                }
            }
        }
        cx.notify();
    }

    /// The rename field's selected range as (lo, hi) char indices, if any.
    fn rename_sel(&self) -> Option<(usize, usize)> {
        let r = self.rename.as_ref()?;
        let a = r.anchor?;
        if a == r.cursor {
            return None;
        }
        Some((a.min(r.cursor), a.max(r.cursor)))
    }

    /// Delete the rename selection; returns whether there was one.
    pub(super) fn rename_delete_sel(&mut self) -> bool {
        if let Some((lo, hi)) = self.rename_sel() {
            if let Some(r) = self.rename.as_mut() {
                let (bl, bh) = (char_byte(&r.text, lo), char_byte(&r.text, hi));
                r.text.replace_range(bl..bh, "");
                r.cursor = lo;
                r.anchor = None;
            }
            true
        } else {
            if let Some(r) = self.rename.as_mut() {
                r.anchor = None;
            }
            false
        }
    }

    /// Insert `s` at the rename cursor, replacing any selection first.
    pub(super) fn rename_insert(&mut self, s: &str) {
        self.rename_delete_sel();
        if let Some(r) = self.rename.as_mut() {
            let b = char_byte(&r.text, r.cursor);
            r.text.insert_str(b, s);
            r.cursor += s.chars().count();
        }
    }

    /// Move (or extend) the rename cursor. `word` jumps by word, `select`
    /// extends the selection (Option+Shift selects a word at a time).
    fn rename_move_h(&mut self, left: bool, word: bool, select: bool) {
        let Some(r) = self.rename.as_ref() else {
            return;
        };
        let s = r.text.clone();
        let end = s.chars().count();
        let cursor = r.cursor.min(end);
        let target = match (left, word) {
            (true, true) => prev_word_boundary(&s, cursor),
            (true, false) => cursor.saturating_sub(1),
            (false, true) => next_word_boundary(&s, cursor),
            (false, false) => (cursor + 1).min(end),
        };
        let sel = self.rename_sel();
        let Some(r) = self.rename.as_mut() else {
            return;
        };
        if select {
            if r.anchor.is_none() {
                r.anchor = Some(cursor);
            }
            r.cursor = target;
            if r.anchor == Some(target) {
                r.anchor = None;
            }
        } else if let Some((lo, hi)) = sel {
            r.cursor = if word {
                target
            } else if left {
                lo
            } else {
                hi
            };
            r.anchor = None;
        } else {
            r.cursor = target;
            r.anchor = None;
        }
    }

    /// Keystrokes while a rename field is active. Full text editing: arrows
    /// move, Option jumps words, Cmd jumps to the ends, Shift extends the
    /// selection, Cmd+A/C/X/V work on the selection.
    pub(super) fn handle_rename_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let cmd = ks.modifiers.platform;
        let alt = ks.modifiers.alt;
        let shift = ks.modifiers.shift;
        match ks.key.as_str() {
            "escape" => {
                self.rename = None;
                cx.notify();
            }
            "enter" => self.commit_rename(cx),
            "left" | "right" => {
                let left = ks.key == "left";
                if cmd {
                    if let Some(r) = self.rename.as_mut() {
                        let end = r.text.chars().count();
                        let cursor = r.cursor;
                        if shift && r.anchor.is_none() {
                            r.anchor = Some(cursor);
                        }
                        r.cursor = if left { 0 } else { end };
                        if !shift {
                            r.anchor = None;
                        }
                    }
                } else {
                    self.rename_move_h(left, alt, shift);
                }
                cx.notify();
            }
            "a" if cmd => {
                if let Some(r) = self.rename.as_mut() {
                    let end = r.text.chars().count();
                    if end == 0 {
                        r.anchor = None;
                    } else {
                        r.anchor = Some(0);
                        r.cursor = end;
                    }
                }
                cx.notify();
            }
            "c" if cmd => {
                let text = match self.rename_sel() {
                    Some((lo, hi)) => self.rename.as_ref().map(|r| {
                        r.text[char_byte(&r.text, lo)..char_byte(&r.text, hi)].to_string()
                    }),
                    None => self.rename.as_ref().map(|r| r.text.clone()),
                };
                if let Some(text) = text {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }
            "x" if cmd => {
                if let Some((lo, hi)) = self.rename_sel() {
                    if let Some(r) = self.rename.as_ref() {
                        let cut =
                            r.text[char_byte(&r.text, lo)..char_byte(&r.text, hi)].to_string();
                        cx.write_to_clipboard(ClipboardItem::new_string(cut));
                    }
                    self.rename_delete_sel();
                    cx.notify();
                }
            }
            "v" if cmd => {
                if let Some(t) = cx.read_from_clipboard().and_then(|i| i.text()) {
                    self.rename_insert(t.trim());
                    cx.notify();
                }
            }
            "backspace" => {
                if !self.rename_delete_sel() {
                    if let Some(r) = self.rename.as_mut() {
                        if r.cursor > 0 {
                            let start = char_byte(&r.text, r.cursor - 1);
                            let stop = char_byte(&r.text, r.cursor);
                            r.text.replace_range(start..stop, "");
                            r.cursor -= 1;
                        }
                    }
                }
                cx.notify();
            }
            "delete" => {
                if !self.rename_delete_sel() {
                    if let Some(r) = self.rename.as_mut() {
                        let end = r.text.chars().count();
                        if r.cursor < end {
                            let start = char_byte(&r.text, r.cursor);
                            let stop = char_byte(&r.text, r.cursor + 1);
                            r.text.replace_range(start..stop, "");
                        }
                    }
                }
                cx.notify();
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

    /// Duplicate a file/folder as "name copy" (Finder-style), recursively.
    pub(super) fn duplicate_entry(&mut self, pane: usize, path: PathBuf, cx: &mut Context<Self>) {
        let Some(parent) = path.parent() else { return };
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let ext = path.extension().map(|e| e.to_string_lossy().into_owned());
        let base = match &ext {
            Some(e) => format!("{stem} copy.{e}"),
            None => format!("{stem} copy"),
        };
        let dest = unique_child(parent, &base);
        let _ = pane;
        let label = i18n::fmt_duplicating(&path_label(&path));
        self.start_transfer(vec![(path, dest)], TransferKind::Copy, ConflictPolicy::KeepBoth, label, Record::Fresh, cx);
    }

    /// Make a Finder alias of `path` in the same folder.
    pub(super) fn make_alias(&mut self, pane: usize, path: PathBuf, cx: &mut Context<Self>) {
        let Some(parent) = path.parent() else { return };
        let script = format!(
            "tell application \"Finder\" to make alias file to (POSIX file \"{}\") at (POSIX file \"{}\")",
            path.to_string_lossy(),
            parent.to_string_lossy()
        );
        let _ = Command::new("osascript").arg("-e").arg(script).status();
        self.refresh_pane(pane, cx);
    }

    /// Where "Make Symlink" puts links made from `pane`: the other pane's
    /// folder in split view (Double Commander-style), else None (beside the
    /// originals).
    pub(super) fn symlink_dest(&self, pane: usize) -> Option<PathBuf> {
        if self.panes.len() < 2 {
            return None;
        }
        let other = 1 - pane.min(1);
        let tab = self.tab(other);
        (tab.remote.is_none() && !tab.settings && !tab.is_finder_recents()).then(|| tab.current_dir.clone())
    }

    /// Create a symbolic link to each of `targets`: in the other pane's folder
    /// when split (keeping the name), otherwise beside the original as
    /// "name symlink". Undo removes the links.
    pub(super) fn make_symlinks(&mut self, pane: usize, targets: Vec<PathBuf>, cx: &mut Context<Self>) {
        if targets.is_empty() || self.tab(pane).remote.is_some() {
            return;
        }
        let dest = self.symlink_dest(pane);
        let mut made = Vec::new();
        let mut failed = None;
        for t in &targets {
            let (Some(parent), Some(name)) = (t.parent(), t.file_name()) else { continue };
            let name = name.to_string_lossy();
            let link = match &dest {
                Some(d) if d.as_path() != parent => unique_child(d, &name),
                _ => unique_child(parent, &format!("{name} symlink")),
            };
            match std::os::unix::fs::symlink(t, &link) {
                Ok(()) => made.push(link),
                Err(e) => failed = Some(i18n::fmt_symlink_failed(&name, &e.to_string())),
            }
        }
        if !made.is_empty() {
            self.push_undo(UndoOp::Created(made));
        }
        if let Some(msg) = failed {
            self.set_notice(msg, cx);
        }
        for p in 0..self.panes.len() {
            self.refresh_pane(p, cx);
        }
    }

    /// Compress a file/folder into a `.zip` beside it (Finder uses `ditto`).
    /// Zip a file/folder beside itself, off-thread so a big folder can't
    /// freeze the UI while `ditto` runs.
    pub(super) fn compress_entry(&mut self, pane: usize, path: PathBuf, cx: &mut Context<Self>) {
        let Some(parent) = path.parent() else { return };
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let dest = unique_child(parent, &format!("{stem}.zip"));
        cx.spawn(async move |this, cx| {
            cx.background_spawn(async move {
                let _ = Command::new("ditto")
                    .args(["-c", "-k", "--sequesterRsrc", "--keepParent"])
                    .arg(&path)
                    .arg(&dest)
                    .status();
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                if this.pane_has_tabs(pane) {
                    this.refresh_pane(pane, cx);
                }
            });
        })
        .detach();
    }

    /// "Extract Here" (context menu on archives): unpack into a folder named
    /// after the archive, beside it. Runs off-thread; the listing refreshes
    /// when it finishes.
    pub(super) fn extract_archive(&mut self, pane: usize, path: PathBuf, cx: &mut Context<Self>) {
        let Some(parent) = path.parent() else { return };
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        // "proj.tar.gz" extracts into "proj", not "proj.tar".
        let stem = match archive_suffix(&path) {
            Some(sfx) => name[..name.len() - sfx.len()].to_string(),
            None => return,
        };
        let dest = unique_child(parent, &stem);
        cx.spawn(async move |this, cx| {
            cx.background_spawn(async move {
                if fs::create_dir_all(&dest).is_err() {
                    return;
                }
                if let Some(mut c) = archive_extract_command(&path) {
                    let _ = c.arg(&dest).stdout(Stdio::null()).stderr(Stdio::null()).status();
                }
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                if this.pane_has_tabs(pane) {
                    this.refresh_pane(pane, cx);
                }
            });
        })
        .detach();
    }

    /// Run a user script action on `targets`, off the UI thread. The paths are
    /// passed as arguments and as `$FOLIO_PATHS`; `$FOLIO_DIR` is the pane's
    /// folder (also the working directory). Refreshes the pane when it finishes
    /// (the script may have created/renamed/deleted files).
    pub(super) fn run_script_action(
        &mut self,
        pane: usize,
        script: PathBuf,
        targets: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let tab = self.tab(pane);
        let dir = if tab.is_finder_recents() {
            let Some(parent) = targets.first().and_then(|p| p.parent()) else { return };
            parent.to_owned()
        } else {
            tab.current_dir.clone()
        };
        let paths_env = targets
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("\n");
        cx.spawn(async move |this, cx| {
            let d = dir.clone();
            cx.background_spawn(async move {
                let _ = Command::new(&script)
                    .args(&targets)
                    .current_dir(&d)
                    .env("FOLIO_DIR", &d)
                    .env("FOLIO_PATHS", &paths_env)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                if this.pane_has_tabs(pane) {
                    this.refresh_pane(pane, cx);
                }
            });
        })
        .detach();
    }

    /// Open `path` with a specific application.
    pub(super) fn open_with(&mut self, app: &Path, path: &Path, cx: &mut Context<Self>) {
        let _ = Command::new("open").arg("-a").arg(app).arg(path).spawn();
        self.close_context_menu(cx);
    }

    /// Set (or clear, index 0) the Finder color label / tag on `path`.
    pub(super) fn set_tag(&mut self, pane: usize, path: PathBuf, label: u8, cx: &mut Context<Self>) {
        let script = format!(
            "tell application \"Finder\" to set label index of (POSIX file \"{}\" as alias) to {label}",
            path.to_string_lossy()
        );
        let _ = Command::new("osascript").arg("-e").arg(script).status();
        self.close_context_menu(cx);
        self.refresh_pane(pane, cx);
    }

    /// Rotate an image in place by `degrees` (Quick Action).
    pub(super) fn rotate_image(&mut self, pane: usize, path: PathBuf, degrees: i32, cx: &mut Context<Self>) {
        let _ = Command::new("sips").arg("-r").arg(degrees.to_string()).arg(&path).status();
        self.close_context_menu(cx);
        self.refresh_after_edit(pane, path, cx);
    }

    /// Convert an image to another format beside the original (Quick Action).
    /// `fmt` is the sips format name; `ext` the new file extension.
    pub(super) fn convert_image(&mut self, pane: usize, path: PathBuf, fmt: &str, ext: &str, cx: &mut Context<Self>) {
        if let Some(parent) = path.parent() {
            let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let dest = unique_child(parent, &format!("{stem}.{ext}"));
            let _ = Command::new("sips")
                .args(["-s", "format", fmt])
                .arg(&path)
                .arg("--out")
                .arg(&dest)
                .status();
        }
        self.close_context_menu(cx);
        self.refresh_pane(pane, cx);
    }

    /// Remove an image's background via the native Vision helper, writing a new
    /// transparent PNG beside it. Runs in the background (Vision can take a sec).
    pub(super) fn remove_background(&mut self, pane: usize, path: PathBuf, cx: &mut Context<Self>) {
        self.close_context_menu(cx);
        let Some(tool) = removebg_path() else { return };
        let Some(parent) = path.parent() else { return };
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let dest = unique_child(parent, &format!("{stem} (no background).png"));
        cx.spawn(async move |this, cx| {
            let ok = cx
                .background_spawn(async move {
                    Command::new(&tool)
                        .arg(&path)
                        .arg(&dest)
                        .status()
                        .map(|s| s.success())
                        .unwrap_or(false)
                })
                .await;
            if ok {
                let _ = this.update(cx, |this, cx| this.refresh_pane(pane, cx));
            }
        })
        .detach();
    }

    /// Compute a folder's total size in the background (once) and cache it, then
    /// repaint so List view can show it. No-op if cached or already computing.
    pub(super) fn ensure_folder_size(&self, dir: PathBuf, cx: &mut Context<Self>) {
        if !crate::macos::has_full_disk_access() || folder_size_lookup(&dir).is_some() {
            return;
        }
        let pending = FOLDER_SIZE_PENDING.get_or_init(|| Mutex::new(HashSet::new()));
        if !pending.lock().unwrap().insert(dir.clone()) {
            return; // already in flight
        }
        cx.spawn(async move |this, cx| {
            let d = dir.clone();
            let (mtime, size) = cx
                .background_spawn(async move {
                    // mtime first: a change racing the walk leaves a newer one
                    // on disk, so the next listing invalidates this total.
                    let mtime = fs::metadata(&d).and_then(|m| m.modified()).ok();
                    (mtime, dir_total_size(&d))
                })
                .await;
            let _ = this.update(cx, |_, cx| {
                folder_size_store(dir.clone(), mtime, size);
                FOLDER_SIZE_PENDING
                    .get_or_init(|| Mutex::new(HashSet::new()))
                    .lock()
                    .unwrap()
                    .remove(&dir);
                cx.notify();
            });
        })
        .detach();
    }

    /// The badge state for an item: syncing if a download/evict is in flight,
    /// online-only if it's a cloud placeholder, else local (no badge). Only
    /// files under a cloud root are stat'd (cheap, cached) — everything else is
    /// free.
    pub(super) fn cloud_state(&self, path: &Path, is_dir: bool) -> CloudSync {
        if self.cloud_busy.contains(path) {
            return CloudSync::Syncing;
        }
        if !is_dir && cloud_kind(path).is_some() && cached_dataless(path) {
            return CloudSync::OnlineOnly;
        }
        CloudSync::Local
    }

    /// Download (materialize) online-only cloud files to disk. `path` may be a
    /// file or a folder (downloads its online-only descendants). Runs the
    /// `cloudctl` helper per file in the background; badges show ↻ meanwhile.
    pub(super) fn cloud_download(&mut self, pane: usize, path: PathBuf, cx: &mut Context<Self>) {
        self.close_context_menu(cx);
        let Some(tool) = cloudctl_path() else { return };
        // Gather the online-only files to fetch (the file itself, or a folder's
        // dataless descendants — capped so a giant tree can't spawn thousands).
        let targets = collect_cloud_files(&path, /* want_dataless */ true, 2000);
        if targets.is_empty() {
            return;
        }
        for t in &targets {
            self.cloud_busy.insert(t.clone());
        }
        cx.notify();
        let dir = self.tab(pane).current_dir.clone();
        cx.spawn(async move |this, cx| {
            let mut failed: Vec<(PathBuf, String)> = Vec::new();
            for f in targets {
                // The helper bounds itself (300 s for a third-party download);
                // this parent-side deadline is the backstop if it wedges anyway,
                // so one stuck file can't hold up the rest of the batch.
                let (t, path) = (tool.clone(), f.clone());
                let res = cx
                    .background_spawn(async move {
                        let mut cmd = Command::new(&t);
                        cmd.arg("download").arg(&path);
                        run_with_deadline(cmd, CLOUDCTL_DEADLINE)
                    })
                    .await;
                if let Err(e) = res {
                    failed.push((f.clone(), e));
                }
                // Clear each file's ↻ badge as soon as it's done.
                if this
                    .update(cx, |this, cx| {
                        this.cloud_busy.remove(&f);
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
            }
            let _ = this.update(cx, |this, cx| {
                if let Some((f, e)) = failed.first() {
                    let name = path_label(f);
                    this.remote_error = Some(if failed.len() == 1 {
                        i18n::fmt_cloud_download_failed(&name, e)
                    } else {
                        i18n::fmt_cloud_download_failures(failed.len(), &name, e)
                    });
                }
                // Re-read the folder so freshly-materialized files lose the badge.
                if this.tab_opt(pane).is_some_and(|t| t.current_dir == dir) {
                    this.refresh_pane(pane, cx);
                } else {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// "Sync Now" for a cloud folder: start the provider's sync app if it's
    /// quit (a File Provider store only syncs while it runs) and have the File
    /// Provider daemon re-enumerate the folder, then watch it until the sync
    /// settles and reload once to show the result. The regular folder watcher
    /// can't be relied on here: providers apply remote changes without bumping
    /// the folder's mtime, so without this you'd have to leave and come back.
    pub(super) fn cloud_sync(&mut self, pane: usize, dir: PathBuf, cx: &mut Context<Self>) {
        self.close_context_menu(cx);
        let Some(tool) = cloudctl_path() else { return };
        let name = cloud_provider_name(&dir);
        // A newer Sync Now (or leaving the folder) retires this session's watch.
        self.cloud_sync_gen += 1;
        let sync_gen = self.cloud_sync_gen;
        self.set_notice_sticky(i18n::fmt_cloud_status(&name, 0, 0), cx);
        cx.spawn(async move |this, cx| {
            let d = dir.clone();
            let t = tool.clone();
            let (out, base) = cx
                .background_spawn(async move {
                    // Snapshot before the nudge so changes it triggers count.
                    let base = cloud_fingerprint(&d);
                    (Command::new(&t).arg("sync").arg(&d).output(), base)
                })
                .await;
            let launched = match out {
                Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().starts_with("launched"),
                other => {
                    let err = match other {
                        Ok(o) => String::from_utf8_lossy(&o.stderr).trim().to_string(),
                        Err(e) => i18n::fmt_sync_failed(&e.to_string()),
                    };
                    let _ = this.update(cx, |this, cx| {
                        if this.cloud_sync_gen == sync_gen {
                            this.notice = None;
                            this.remote_error = Some(err);
                            cx.notify();
                        }
                    });
                    return;
                }
            };
            if launched {
                let _ = this.update(cx, |this, cx| {
                    if this.cloud_sync_gen == sync_gen {
                        this.set_notice_sticky(i18n::fmt_sync_started(&name), cx);
                    }
                });
            }

            // Watch: poll the listing + in-flight transfers once a second. It's
            // settled once nothing is transferring and the listing has held
            // still for a couple of seconds after a change; with no change at
            // all, give up after a quiet spell (longer when the app just
            // started and has to catch up). Hard cap so it can't run forever.
            let started = Instant::now();
            let quiet = Duration::from_secs(if launched { 30 } else { 8 });
            const SETTLE: Duration = Duration::from_secs(2);
            const CAP: Duration = Duration::from_secs(300);
            let mut last = base.clone();
            let mut last_change: Option<Instant> = None;
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                // Still the live session, still looking at this folder?
                let live = this.update(cx, |this, cx| {
                    let ok = this.cloud_sync_gen == sync_gen
                        && this.tab_opt(pane).is_some_and(|t| t.current_dir == dir);
                    if !ok && this.cloud_sync_gen == sync_gen {
                        this.notice = None;
                        cx.notify();
                    }
                    ok
                });
                if !matches!(live, Ok(true)) {
                    return;
                }
                let d = dir.clone();
                let t = tool.clone();
                let (fp, busy) = cx
                    .background_spawn(async move { (cloud_fingerprint(&d), cloud_busy_count(&t, &d)) })
                    .await;
                if fp != last {
                    last = fp;
                    last_change = Some(Instant::now());
                }
                let changes = fingerprint_diff(&base, &last);
                let settled = busy == 0 && last_change.is_some_and(|t| t.elapsed() >= SETTLE);
                let idle = busy == 0 && last_change.is_none() && started.elapsed() >= quiet;
                let timed_out = started.elapsed() >= CAP;
                let _ = this.update(cx, |this, cx| {
                    if settled || idle || timed_out {
                        this.refresh_pane(pane, cx);
                        let msg = if timed_out && (busy > 0 || !settled) {
                            i18n::fmt_sync_background(&name)
                        } else if changes == 0 {
                            i18n::fmt_sync_up_to_date(&name)
                        } else {
                            i18n::fmt_sync_completed(&name, changes)
                        };
                        this.set_notice(msg, cx);
                    } else {
                        this.set_notice_sticky(i18n::fmt_cloud_status(&name, busy, changes), cx);
                    }
                });
                if settled || idle || timed_out {
                    return;
                }
            }
        })
        .detach();
    }

    /// Free up space: evict downloaded cloud files back to online-only. iCloud
    /// only (third-party eviction is driven by the provider's own app). `path`
    /// may be a file or a folder (evicts its materialized descendants).
    pub(super) fn cloud_evict(&mut self, pane: usize, path: PathBuf, cx: &mut Context<Self>) {
        self.close_context_menu(cx);
        let Some(tool) = cloudctl_path() else { return };
        let targets = collect_cloud_files(&path, /* want_dataless */ false, 5000);
        if targets.is_empty() {
            return;
        }
        for t in &targets {
            self.cloud_busy.insert(t.clone());
        }
        cx.notify();
        let dir = self.tab(pane).current_dir.clone();
        cx.spawn(async move |this, cx| {
            let all = targets.clone();
            let err = cx
                .background_spawn(async move {
                    let mut last_err = None;
                    for f in &targets {
                        let out = Command::new(&tool).arg("evict").arg(f).output();
                        if let Ok(o) = out {
                            if !o.status.success() {
                                last_err = Some(String::from_utf8_lossy(&o.stderr).trim().to_string());
                            }
                        }
                    }
                    last_err
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                for f in &all {
                    this.cloud_busy.remove(f);
                }
                if let Some(e) = err.filter(|e| !e.is_empty()) {
                    this.remote_error = Some(e);
                }
                if this.tab_opt(pane).is_some_and(|t| t.current_dir == dir) {
                    this.refresh_pane(pane, cx);
                } else {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Set the file as the desktop picture on every display (Service).
    pub(super) fn set_desktop_picture(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let script = format!(
            "tell application \"System Events\" to set picture of every desktop to \"{}\"",
            path.to_string_lossy()
        );
        let _ = Command::new("osascript").arg("-e").arg(script).status();
        self.close_context_menu(cx);
    }

    /// After an in-place edit, drop stale caches and refresh the listing.
    fn refresh_after_edit(&mut self, pane: usize, path: PathBuf, cx: &mut Context<Self>) {
        PREVIEW_CACHE.with(|c| {
            c.borrow_mut().remove(&path);
        });
        INFO_CACHE.with(|c| {
            c.borrow_mut().remove(&path);
        });
        self.refresh_pane(pane, cx);
        if self.tab(pane).anchor.as_deref() == Some(path.as_path()) {
            let gallery = self.tab(pane).view == ViewMode::Gallery;
            self.ensure_preview(path.clone(), gallery, cx);
            self.ensure_info(path, cx);
        }
    }

    pub(super) fn paste_into(&mut self, pane: usize, dir: PathBuf, cx: &mut Context<Self>) {
        self.paste_into_pane(pane, dir, false, cx);
    }

    pub(super) fn paste_into_pane(&mut self, pane: usize, dest_dir: PathBuf, force_move: bool, cx: &mut Context<Self>) {
        if self.tab(pane).remote.is_some() || is_finder_recents(&dest_dir) || !dest_dir.is_dir() {
            return;
        }
        let pb_paths = pasteboard_file_paths();
        let change_count = pasteboard_change_count();
        let active_cut = self.clipboard.as_ref()
            .filter(|clip| clip.is_current_cut(change_count));
        let clear_cut_on_start = active_cut.is_some();
        let srcs = if let Some(clip) = active_cut {
            clip.paths.clone()
        } else {
            self.clear_cut_clipboard(cx);
            pb_paths
        };
        if srcs.is_empty() {
            self.set_notice(i18n::s().nothing_to_paste.into(), cx);
            return;
        }
        let kind = if force_move || clear_cut_on_start { TransferKind::Move } else { TransferKind::Copy };
        self.plan_transfer(pane, dest_dir, srcs, kind, clear_cut_on_start, cx);
    }

    fn plan_transfer(&mut self, pane: usize, dest_dir: PathBuf, srcs: Vec<PathBuf>, kind: TransferKind,
                     clear_cut_on_start: bool, cx: &mut Context<Self>) {
        if is_finder_recents(&dest_dir) { return; }
        let PastePlan { ready, conflicts, skipped_same_dir } = plan_paste_items(&srcs, &dest_dir, kind);
        if ready.is_empty() && conflicts.is_empty() {
            if kind == TransferKind::Move && skipped_same_dir > 0 {
                if clear_cut_on_start {
                    self.clear_cut_clipboard(cx);
                }
                self.set_notice(i18n::s().already_in_folder.into(), cx);
            }
            return;
        }
        if conflicts.is_empty() {
            if clear_cut_on_start {
                self.clear_cut_clipboard(cx);
            }
            let label = i18n::fmt_transfer_label(kind == TransferKind::Move, ready.len(), &path_label(&dest_dir));
            self.start_transfer_plan(pane, dest_dir, ready, kind, label, Record::Fresh, cx);
        } else {
            self.conflict_dialog = Some(ConflictDialog {
                pane, dest_dir, kind, clear_cut_on_start, ready, conflicts, index: 0, apply_all: false,
            });
            cx.notify();
        }
    }

    fn resolve_conflict(&mut self, choice: ConflictPolicy, cx: &mut Context<Self>) {
        let Some(mut dialog) = self.conflict_dialog.take() else { return };
        let end = if dialog.apply_all { dialog.conflicts.len() } else { dialog.index + 1 };
        if choice != ConflictPolicy::Skip {
            dialog.ready.extend(dialog.conflicts[dialog.index..end].iter().map(|entry| TransferItem {
                src: entry.src.clone(), dest: entry.dest.clone(), policy: choice,
            }));
        }
        if end < dialog.conflicts.len() {
            dialog.index = end;
            self.conflict_dialog = Some(dialog);
        } else {
            if dialog.clear_cut_on_start {
                self.clear_cut_clipboard(cx);
            }
            if dialog.ready.is_empty() {
                self.set_notice(i18n::s().paste_skipped.into(), cx);
            } else {
                let label = i18n::fmt_transfer_label(
                    dialog.kind == TransferKind::Move, dialog.ready.len(), &path_label(&dialog.dest_dir),
                );
                self.start_transfer_plan(dialog.pane, dialog.dest_dir, dialog.ready, dialog.kind, label, Record::Fresh, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn cancel_conflict_dialog(&mut self, cx: &mut Context<Self>) {
        self.conflict_dialog = None;
        cx.notify();
    }

    pub(super) fn render_conflict_dialog(&self, cx: &Context<Self>) -> impl IntoElement {
        let t = theme();
        let s = i18n::s();
        let dialog = self.conflict_dialog.as_ref().expect("only when open");
        let entry = &dialog.conflicts[dialog.index];
        let details = |label, is_dir, size: Option<u64>, modified| {
            div()
                .flex_1().min_w_0().p_3().rounded_md().bg(rgb(t.hover))
                .flex().flex_col().gap_1().text_xs().text_color(rgb(t.text_muted))
                .child(div().font_weight(FontWeight::SEMIBOLD).text_color(rgb(t.text)).child(label))
                .child(div().child(s.size).child(" · ").child(size.map_or_else(|| "--".into(), |size| format_size(is_dir, size))))
                .child(div().child(s.modified).child(" · ").child(format_date(modified)))
        };
        let button = |id, label, choice| {
            div().id(id).px_3().py_1().rounded_md().cursor_pointer()
                .bg(rgb(t.hover)).hover(|s| s.bg(rgb(t.selected)))
                .child(label)
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    if let Some(choice) = choice {
                        this.resolve_conflict(choice, cx);
                    } else {
                        this.cancel_conflict_dialog(cx);
                    }
                }))
        };

        modal_backdrop(cx.listener(|this, _, _, cx| this.cancel_conflict_dialog(cx)))
            .child(
                div()
                    .w(px(480.0)).max_w_full().flex().flex_col().gap_4().p_5()
                    .rounded_lg().bg(rgb(t.surface)).border_1().border_color(rgb(t.border_strong)).shadow_lg()
                    .text_color(rgb(t.text))
                    .on_mouse_down(MouseButton::Left, |_, _, cx: &mut App| cx.stop_propagation())
                    .child(div().flex().justify_between().items_center()
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(s.conflict_title))
                        .child(div().text_xs().text_color(rgb(t.text_muted))
                            .child(i18n::fmt_conflict_progress(dialog.index + 1, dialog.conflicts.len()))))
                    .child(div().text_sm().child(i18n::fmt_conflict_message(&path_label(&entry.dest))))
                    .child(div().flex().gap_2()
                        .child(details(s.conflict_source, entry.src_is_dir, entry.src_size, entry.src_modified))
                        .child(details(s.conflict_existing, entry.dest_is_dir, entry.dest_size, entry.dest_modified)))
                    .when(dialog.index + 1 < dialog.conflicts.len(), |card| card.child(
                        div().id("paste-apply-all").flex().items_center().gap_2().cursor_pointer().text_sm()
                            .child(div().size(px(15.0)).rounded_sm().border_1().border_color(rgb(t.border_strong))
                                .flex().items_center().justify_center()
                                .when(dialog.apply_all, |check| check.bg(rgb(t.accent)).text_color(rgb(t.bg)).child("✓")))
                            .child(s.conflict_apply_all)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                if let Some(dialog) = this.conflict_dialog.as_mut() {
                                    dialog.apply_all = !dialog.apply_all;
                                    cx.notify();
                                }
                            })),
                    ))
                    .child(div().flex().justify_end().flex_wrap().gap_2().text_sm()
                        .child(button("paste-cancel", s.cancel, None))
                        .child(button("paste-skip", s.conflict_skip, Some(ConflictPolicy::Skip)))
                        .child(button("paste-keep", s.conflict_keep_both, Some(ConflictPolicy::KeepBoth)))
                        .child(button("paste-replace", s.conflict_replace, Some(ConflictPolicy::Replace)))),
            )
    }

    /// Compress one entry (ditto, like before) or several into one Archive.zip.
    pub(super) fn compress_targets(&mut self, pane: usize, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.len() == 1 {
            let p = paths.into_iter().next().unwrap();
            return self.compress_entry(pane, p, cx);
        }
        let Some(parent) = paths.first().and_then(|p| p.parent()).map(Path::to_path_buf) else {
            return;
        };
        let Some(common) = parent.ancestors().find(|dir| {
            paths.iter().all(|p| p.parent().is_some_and(|parent| parent.starts_with(dir)))
        }) else { return };
        let common = common.to_owned();
        let dest = unique_child(&parent, "Archive.zip");
        cx.spawn(async move |this, cx| {
            cx.background_spawn(async move {
                // Keep distinct paths when Recents contains matching basenames.
                let names = paths.iter()
                    .map(|p| p.strip_prefix(&common).unwrap().to_string_lossy().into_owned())
                    .collect::<Vec<_>>();
                let _ = zip_command(&common, &dest, &names).status();
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                if this.pane_has_tabs(pane) {
                    this.refresh_pane(pane, cx);
                }
            });
        })
        .detach();
    }

    /// Where ⌘V lands: the focused column's folder in Column view, else the
    /// pane's folder.
    pub(super) fn paste_destination(&self, pane: usize) -> PathBuf {
        let tab = self.tab(pane);
        if tab.view == ViewMode::Columns && tab.col_active > 0 {
            if let Some(d) = tab.col_chain.get(tab.col_active - 1) {
                return d.clone();
            }
        }
        tab.current_dir.clone()
    }
}
