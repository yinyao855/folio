use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, ClickEvent, ClipboardItem, Context, div, KeyDownEvent, MouseButton,
    prelude::*, px, relative, rgb, Window,
};

use crate::fs_listing::{
    clear_column_cache, dir_total_size, folder_size_lookup, FOLDER_SIZE_PENDING,
    folder_size_store,
};
use crate::fs_ops::{
    archive_extract_command, archive_suffix, ConflictPolicy, FileJob, JobProgress, push_capped,
    Record, rename_excl, rename_no_clobber, reverse_steps, revert_renames, run_transfer,
    transfer_undo_op, TransferKind, trash_path, trash_unchanged, tree_size_count, tree_stamp,
    UndoEntry, UndoOp, unique_child, zip_command,
};
use crate::keymap::{char_byte, next_word_boundary, prev_word_boundary};
use crate::macos::{
    cached_dataless, cloud_busy_count, cloud_fingerprint, cloud_kind, cloud_provider_name,
    CLOUDCTL_DEADLINE, cloudctl_path, collect_cloud_files, fingerprint_diff, icon_element_sized,
    pasteboard_file_paths, removebg_path, run_with_deadline,
};
use crate::model::{
    BatchMode, BatchRename, CloudSync, format_size, group_digits, InfoPanel, items_label,
    mode_string, path_label, Rename, RENAME_ERR_COLOR, ViewMode,
};
use crate::prefs::prefs;
use crate::preview::{gather_info, INFO_CACHE, PREVIEW_CACHE};
use crate::sftp::{sftp_delete, sftp_rename};
use crate::theme::theme;
use crate::ui_widgets::modal_backdrop;
use super::Shuffle;


impl Shuffle {

    pub(super) fn new_folder(&mut self, pane: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab(pane).remote.is_some() {
            self.new_remote_item(pane, true, cx);
            return;
        }
        let path = unique_child(&self.tab(pane).current_dir, "untitled folder");
        if fs::create_dir(&path).is_ok() {
            self.push_undo(UndoOp::Created(vec![path.clone()]));
            self.refresh_pane(pane, cx);
            self.reveal_and_rename(pane, path, window, cx);
        }
    }

    pub(super) fn new_file(&mut self, pane: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab(pane).remote.is_some() {
            self.new_remote_item(pane, false, cx);
            return;
        }
        let path = unique_child(&self.tab(pane).current_dir, "untitled file");
        if fs::File::create(&path).is_ok() {
            self.push_undo(UndoOp::Created(vec![path.clone()]));
            self.refresh_pane(pane, cx);
            self.reveal_and_rename(pane, path, window, cx);
        }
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
                    self.remote_error = Some(format!("Couldn't delete {}", items_label(failed)));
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
        if !dest_dir.is_dir() {
            return;
        }
        let pairs: Vec<(PathBuf, PathBuf)> = srcs
            .into_iter()
            .filter(|src| {
                src.parent() != Some(dest_dir.as_path()) && dest_dir != *src && !dest_dir.starts_with(src)
            })
            .filter_map(|src| {
                let dest = dest_dir.join(src.file_name()?);
                (fs::symlink_metadata(&dest).is_err()).then_some((src, dest))
            })
            .collect();
        if pairs.is_empty() {
            return;
        }
        let label = format!("Moving {} to {}", items_label(pairs.len()), path_label(&dest_dir));
        self.start_transfer(pairs, TransferKind::Move, ConflictPolicy::Skip, label, Record::Fresh, cx);
    }

    /// Copy `srcs` into `dest_dir` as one undoable background job; a taken
    /// name gets a Finder-style " 2" suffix instead of overwriting (picked
    /// atomically at publish time, so same-named sources in one batch and
    /// racing writers can't collide).
    pub(super) fn copy_items(&mut self, dest_dir: PathBuf, srcs: Vec<PathBuf>, cx: &mut Context<Self>) {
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
        let label = format!("Copying {} to {}", items_label(pairs.len()), path_label(&dest_dir));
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
        let (id, prog) = self.begin_file_job(label, cx);
        cx.spawn(async move |this, cx| {
            let as_placed = matches!(record, Record::Revert { as_placed: true, .. });
            let out = cx
                .background_spawn(async move {
                    let mut out = run_transfer(&pairs, kind, policy, &prog);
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
                    let n = out.placed.len();
                    let op = transfer_undo_op(kind, out.placed, as_placed);
                    match record {
                        Record::Fresh => {
                            let label = match kind {
                                TransferKind::Copy => format!("Copy of {}", items_label(n)),
                                TransferKind::Move => format!("Move of {}", items_label(n)),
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
            Some((bytes, _)) if !ip.is_dir => format!("{} ({} bytes)", format_size(false, bytes), group_digits(bytes)),
            Some((bytes, items)) => format!("{} on disk · {}", format_size(false, bytes), items_label(items as usize)),
            None => "Calculating…".to_string(),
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
            .child(row("Kind", ip.info.kind.clone()))
            .child(row("Size", size))
            .child(row("Where", ip.path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()))
            .child(row("Created", ip.info.created.clone()))
            .child(row("Modified", ip.info.modified.clone()))
            .child(row("Last opened", ip.info.accessed.clone()));
        if let Some(d) = &ip.info.dimensions {
            rows = rows.child(row("Dimensions", d.clone()));
        }
        if let Some(c) = &ip.info.color {
            rows = rows.child(row("Color", c.clone()));
        }
        if let Some(sig) = &ip.info.signed {
            rows = rows.child(row("Signed", sig.clone()));
        }
        rows = rows
            .child(row("Owner", if ip.owner.is_empty() { "…".into() } else { ip.owner.clone() }))
            .child(row("Permissions", ip.perms.clone()));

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
                        .child(button("info-copy", "Copy Path").on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_path.to_string_lossy().into_owned()));
                            this.set_notice("Path copied".into(), cx);
                        })))
                        .child(button("info-reveal", "Reveal in Finder").on_click(move |_, _, _| {
                            let _ = Command::new("open").arg("-R").arg(&reveal).spawn();
                        }))
                        .child(button("info-close", "Done").on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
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
            let tmp = from.with_file_name(format!(".shuffle-rename-{}-{i}", std::process::id()));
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
            self.set_notice(format!("Renamed {}", items_label(n)), cx);
        }
        self.refresh_pane(pane, cx);
    }

    pub(super) fn render_batch_rename(&self, cx: &Context<Self>) -> impl IntoElement {
        let t = theme();
        let br = self.batch_rename.as_ref().expect("only when open");
        let plan = br.plan();
        let blocked = plan.iter().any(|(_, _, p)| p.is_some());

        let mode_tab = |mode: BatchMode, label: &'static str| {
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
                .child(label)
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
                .child(field(0, "Find", &br.a))
                .child(field(1, "Replace with", &br.b)),
            BatchMode::Add => {
                let after = br.after;
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(field(0, "Text", &br.a))
                    .child(
                        div()
                            .id("batch-where")
                            .flex()
                            .gap_3()
                            .text_xs()
                            .child(div().flex_none().w(px(80.0)).text_color(rgb(t.text_dim)).child("Where"))
                            .child(
                                div()
                                    .cursor_pointer()
                                    .text_color(rgb(t.accent))
                                    .child(if after { "after name ▾" } else { "before name ▾" }),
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
                .child(field(0, "Name", &br.a))
                .child(field(1, "Start at", &br.b)),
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
            preview = preview.child(div().text_color(rgb(t.text_dim)).child(format!("…and {} more", plan.len() - 8)));
        }

        let n = br.targets.len();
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
                .child(div().text_color(rgb(t.text)).child(format!("Rename {n} Items")))
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .child(mode_tab(BatchMode::Replace, "Replace Text"))
                        .child(mode_tab(BatchMode::Add, "Add Text"))
                        .child(mode_tab(BatchMode::Number, "Number")),
                )
                .child(fields)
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
                                .child("Cancel")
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
                                .child("Rename")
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
            self.set_notice("Nothing to undo".into(), cx);
            return;
        };
        self.revert(entry, true, cx);
    }

    /// ⇧⌘Z: redo the most recently undone file operation.
    pub(super) fn redo_last(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.redo_stack.pop() else {
            self.set_notice("Nothing to redo".into(), cx);
            return;
        };
        self.revert(entry, false, cx);
    }

    /// Carry out `entry`'s reversal; its own inverse goes on the redo stack
    /// (`to_redo`: this is an undo) or back on the undo stack (a redo).
    fn revert(&mut self, entry: UndoEntry, to_redo: bool, cx: &mut Context<Self>) {
        let (did, doing, verb) = if to_redo { ("Undid", "Undoing", "undo") } else { ("Redid", "Redoing", "redo") };
        let UndoEntry { label, op } = entry;
        let gone = |p: &Path| fs::symlink_metadata(p).is_err();
        let from_trash = matches!(op, UndoOp::Trashed(_));
        match op {
            UndoOp::Steps(steps) => {
                let (id, prog) = self.begin_file_job(format!("{doing} {label}"), cx);
                cx.spawn(async move |this, cx| {
                    let (inverse, err) = cx.background_spawn(async move { reverse_steps(steps, &prog) }).await;
                    let _ = this.update(cx, |this, cx| {
                        this.jobs.retain(|j| j.id != id);
                        if !inverse.is_empty() {
                            this.record_inverse(UndoEntry { label: label.clone(), op: UndoOp::Steps(inverse) }, to_redo);
                        }
                        this.set_notice(err.unwrap_or_else(|| format!("{did} {label}")), cx);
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
                    (_, 0) => format!("{did} {label}"),
                    (false, _) => format!("Couldn't {verb} {label} — changed since, so left in place"),
                    (true, n) => format!("{did} {label}; left {} changed since in place", items_label(n)),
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
                    self.set_notice(format!("Couldn't {verb} {label} — the items have moved since"), cx);
                    return;
                }
                let record = Record::Revert { label: label.clone(), to_redo, as_placed: from_trash };
                self.start_transfer(back, TransferKind::Move, ConflictPolicy::Skip, format!("{doing} {label}"), record, cx);
            }
            UndoOp::Renamed(pairs) => {
                let done = revert_renames(&pairs);
                if done.is_empty() {
                    self.set_notice(format!("Couldn't {verb} {label}"), cx);
                    return;
                }
                let inverse = UndoOp::Renamed(done.into_iter().map(|(from, to)| (to, from)).collect());
                self.record_inverse(UndoEntry { label: label.clone(), op: inverse }, to_redo);
            }
        }
        self.set_notice(format!("{did} {label}"), cx);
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
                format!("{} of {}", format_size(false, done), format_size(false, total))
            } else {
                "Preparing…".to_string()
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
        if self.tab(pane).remote.is_some() {
            let locals: Vec<PathBuf> = srcs.into_iter().filter(|p| p.exists()).collect();
            if !locals.is_empty() {
                self.upload_to_remote(pane, dest_dir, locals, cx);
            }
        } else {
            self.move_items(dest_dir, srcs, cx);
        }
    }

    // ----- inline rename -----

    /// Begin renaming `path`: the row's name becomes an editable field.
    pub(super) fn begin_rename(&mut self, pane: usize, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.active_pane = pane;
        let text = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        // Start with the whole name selected, like Finder.
        let end = text.chars().count();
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
            return Some("Names can’t contain “/”");
        }
        if name.contains(':') {
            return Some("Names can’t contain “:”");
        }
        if name == "." || name == ".." {
            return Some("That name is reserved");
        }
        if name.len() > 255 {
            return Some("That name is too long");
        }
        let current = r.path.file_name().map(|n| n.to_string_lossy().into_owned());
        // Renaming to itself (or a case-only variant on this case-insensitive
        // filesystem) is fine; anything else that exists is taken.
        let same = current
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case(name));
        if !same && r.path.parent().is_some_and(|p| p.join(name).exists()) {
            return Some("Another item here already has this name");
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
        let label = format!("Duplicating {}", path_label(&path));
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
        (tab.remote.is_none() && !tab.settings).then(|| tab.current_dir.clone())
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
                Err(e) => failed = Some(format!("Couldn't create a symlink to “{name}”: {e}")),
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
                if pane < this.panes.len() {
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
                if pane < this.panes.len() {
                    this.refresh_pane(pane, cx);
                }
            });
        })
        .detach();
    }

    /// Run a user script action on `targets`, off the UI thread. The paths are
    /// passed as arguments and as `$SHUFFLE_PATHS`; `$SHUFFLE_DIR` is the pane's
    /// folder (also the working directory). Refreshes the pane when it finishes
    /// (the script may have created/renamed/deleted files).
    pub(super) fn run_script_action(
        &mut self,
        pane: usize,
        script: PathBuf,
        targets: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let dir = self.tab(pane).current_dir.clone();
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
                    .env("SHUFFLE_DIR", &d)
                    .env("SHUFFLE_PATHS", &paths_env)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                if pane < this.panes.len() {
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
        if folder_size_lookup(&dir).is_some() {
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
                        format!("Couldn\u{2019}t download \u{201c}{name}\u{201d}: {e}")
                    } else {
                        format!("Couldn\u{2019}t download {} files (e.g. \u{201c}{name}\u{201d}: {e})", failed.len())
                    });
                }
                // Re-read the folder so freshly-materialized files lose the badge.
                if this.tab(pane).current_dir == dir {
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
        self.set_notice_sticky(format!("Syncing changes with {name}…"), cx);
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
                        Err(e) => format!("Sync failed: {e}"),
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
                        this.set_notice_sticky(format!("Started {name} — syncing changes…"), cx);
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
                        && pane < this.panes.len()
                        && this.tab(pane).current_dir == dir;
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
                            format!("{name} is still syncing in the background — folder reloaded with what's arrived so far.")
                        } else if changes == 0 {
                            format!("Up to date with {name}.")
                        } else {
                            let s = if changes == 1 { "" } else { "s" };
                            format!("Synced {changes} change{s} from {name} — folder updated.")
                        };
                        this.set_notice(msg, cx);
                    } else {
                        let mut msg = format!("Syncing changes with {name}…");
                        if busy > 0 {
                            msg.push_str(&format!(" {busy} item{} transferring", if busy == 1 { "" } else { "s" }));
                        } else if changes > 0 {
                            msg.push_str(&format!(" {changes} so far"));
                        }
                        this.set_notice_sticky(msg, cx);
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
                if this.tab(pane).current_dir == dir {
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

    /// Paste the pasteboard's files into `dir` (background copy, then refresh).
    pub(super) fn paste_into(&mut self, _pane: usize, dir: PathBuf, cx: &mut Context<Self>) {
        let srcs = pasteboard_file_paths();
        if srcs.is_empty() {
            return;
        }
        self.copy_items(dir, srcs, cx);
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
        let dest = unique_child(&parent, "Archive.zip");
        cx.spawn(async move |this, cx| {
            cx.background_spawn(async move {
                let names: Vec<String> = paths
                    .iter()
                    .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .collect();
                // ditto can't zip several roots into one archive; zip can.
                let _ = zip_command(&parent, &dest, &names).status();
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                if pane < this.panes.len() {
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
