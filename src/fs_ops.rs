use std::collections::HashSet;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Instant, SystemTime};

use objc2_foundation::{NSFileManager, NSString, NSURL};
use rayon::prelude::*;

use crate::i18n;
use crate::model::path_label;

#[cfg(test)]
use std::cell::RefCell;

/// Whether `path` looks like a raster image we can act on.
pub(crate) fn is_image(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()).map(|e| e.to_lowercase()).as_deref(),
        Some("jpg" | "jpeg" | "png" | "gif" | "heic" | "heif" | "tiff" | "tif" | "bmp" | "webp")
    )
}

/// Whether `path` is a PDF.
pub(crate) fn is_pdf(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).map(|e| e.to_lowercase()).as_deref() == Some("pdf")
}

/// Archive suffixes "Extract Here" can unpack with built-in tools, longest
/// first so `foo.tar.gz` strips as a tarball rather than a ".gz".
const ARCHIVE_SUFFIXES: &[&str] = &[
    ".tar.gz", ".tar.bz2", ".tar.xz", ".tgz", ".tbz", ".txz", ".tar", ".zip",
];

/// The matched archive suffix of `path`, if it's an extractable archive.
pub(crate) fn archive_suffix(path: &Path) -> Option<&'static str> {
    let name = path.file_name()?.to_string_lossy().to_lowercase();
    ARCHIVE_SUFFIXES.iter().find(|s| name.ends_with(*s)).copied()
}

/// The extraction command for `path`, ready for the destination directory to
/// be appended as its final argument (`ditto -xk src DEST` / `tar -xf src -C DEST`).
pub(crate) fn archive_extract_command(path: &Path) -> Option<Command> {
    let suffix = archive_suffix(path)?;
    let mut c;
    if suffix == ".zip" {
        c = Command::new("ditto");
        c.arg("-xk").arg(path);
    } else {
        c = Command::new("tar");
        c.arg("-xf").arg(path).arg("-C");
    }
    Some(c)
}

/// A non-existing child path under `dir` based on `base` (adds " 2", " 3" …).
pub(crate) fn unique_child(dir: &Path, base: &str) -> PathBuf {
    let mut path = dir.join(base);
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{base} {n}"));
        n += 1;
    }
    path
}

/// Total bytes and item count under a folder (symlinks not followed).
pub(crate) fn tree_size_count(p: &Path) -> (u64, u64) {
    let (mut bytes, mut items) = (0u64, 0u64);
    let mut stack = vec![p.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            items += 1;
            match e.file_type() {
                Ok(ft) if ft.is_dir() => stack.push(e.path()),
                Ok(ft) if ft.is_file() => bytes += e.metadata().map(|m| m.len()).unwrap_or(0),
                _ => {}
            }
        }
    }
    (bytes, items)
}

pub(crate) fn zip_command(parent: &Path, dest: &Path, names: &[String]) -> Command {
    let mut command = Command::new("zip");
    command.current_dir(parent).args(["-r", "-q", "-y"]).arg(dest).arg("--").args(names);
    command
}

fn validate_copy_destination(src: &Path, dir: &Path, locale: i18n::Locale) -> std::io::Result<()> {
    if fs::symlink_metadata(src)?.is_dir() && fs::canonicalize(dir)?.starts_with(fs::canonicalize(src)?) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput,
            i18n::strings_for(locale).self_copy));
    }
    Ok(())
}

// ----- file operations: background copy/move with progress + undo ---------
//
// The engine publishes complete items with exclusive renames:
// - every placement goes through the kernel's own exclusive check
//   (`renamex_np(RENAME_EXCL)`, `copyfile(COPYFILE_EXCL)`), so there is no
//   window between "is the name free?" and "take it";
// - copies are written to a hidden `.folio-partial-…` sibling in the
//   destination folder and published with one exclusive rename, so a crash or
//   cancel leaves at most a hidden dotfile (swept once it's a day old);
// - a move that has to copy (another volume) flushes the copy to disk, then
//   deletes only the sources that are still exactly as it read them.

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum TransferKind {
    Copy,
    Move,
}

/// What to do when the destination name is taken.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ConflictPolicy {
    /// Leave the existing item alone and report it.
    Skip,
    /// Take the next free Finder-style name ("name 2.ext").
    KeepBoth,
    Replace,
}

#[derive(Clone, Debug)]
pub(crate) struct TransferItem {
    pub(crate) src: PathBuf,
    pub(crate) dest: PathBuf,
    pub(crate) policy: ConflictPolicy,
}

/// Live progress of one background copy/move, shared with its worker.
pub(crate) struct JobProgress {
    locale: i18n::Locale,
    /// Bytes that need copying; grows while a size walk runs alongside the
    /// copy (0 for pure renames).
    pub(crate) total: AtomicU64,
    pub(crate) done: AtomicU64,
    pub(crate) cancel: AtomicBool,
}

impl Default for JobProgress {
    fn default() -> Self {
        Self {
            locale: i18n::locale(),
            total: AtomicU64::new(0),
            done: AtomicU64::new(0),
            cancel: AtomicBool::new(false),
        }
    }
}

/// A copy/move in flight, as the progress panel sees it.
pub(crate) struct FileJob {
    pub(crate) id: u64,
    pub(crate) label: String,
    pub(crate) started: Instant,
    pub(crate) prog: Arc<JobProgress>,
}

/// Fingerprint of an item tree that changes when any entry does: every
/// entry's relative path, identity, size, mtime and ctime folded into an
/// order-independent digest (constant memory, however big the tree — each
/// undoable copy keeps one). An unreadable tree never authorizes destructive
/// undo.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub(crate) struct TreeStamp {
    bytes: u64,
    items: u64,
    digest: u64,
    pub(crate) complete: bool,
}

/// One item a transfer put in place (`stamp` only where undo needs it).
pub(crate) struct Placed {
    src: PathBuf,
    pub(crate) dest: PathBuf,
    pub(crate) stamp: Option<TreeStamp>,
    /// A partially retired source needs restoration of its missing subtrees
    /// before the destination copy can safely be undone.
    undo_steps: Option<Vec<UndoStep>>,
}

pub(crate) struct TransferOutcome {
    pub(crate) placed: Vec<Placed>,
    /// What went wrong or was kept, for the status line.
    pub(crate) err: Option<String>,
}

/// A reversible file operation. Pairs are (original, where it is now).
pub(crate) enum UndoOp {
    Moved(Vec<(PathBuf, PathBuf)>),
    Renamed(Vec<(PathBuf, PathBuf)>),
    Trashed(Vec<(PathBuf, PathBuf)>),
    /// Items this app created (new folder/file, archive): undo trashes them.
    Created(Vec<PathBuf>),
    /// Items an operation brought into being (copies, things put back from
    /// the Trash) and how they looked then: undo trashes only the unchanged.
    Placed(Vec<(PathBuf, Option<TreeStamp>)>),
    Steps(Vec<UndoStep>),
}

pub(crate) enum UndoStep {
    Check { path: PathBuf, stamp: TreeStamp },
    Transfer { src: PathBuf, dest: PathBuf, kind: TransferKind, as_placed: bool },
    Trash { path: PathBuf, stamp: Option<TreeStamp> },
}

impl UndoOp {
    pub(crate) fn label(&self) -> String {
        match self {
            UndoOp::Moved(p) => i18n::fmt_move_of(p.len()),
            UndoOp::Renamed(p) if p.len() == 1 => i18n::fmt_rename_of_name(&path_label(&p[0].1)),
            UndoOp::Renamed(p) => i18n::fmt_rename_of(p.len()),
            UndoOp::Trashed(p) => i18n::fmt_trash_of(p.len()),
            UndoOp::Created(p) if p.len() == 1 => i18n::fmt_new_item_name(&path_label(&p[0])),
            UndoOp::Created(p) => i18n::fmt_new_items(p.len()),
            UndoOp::Placed(p) => i18n::fmt_copy_of(p.len()),
            UndoOp::Steps(_) => i18n::s().partial_move.into(),
        }
    }
}

/// An undo/redo stack entry. Undoing one records its inverse on the redo
/// stack (and vice versa) under the same label.
pub(crate) struct UndoEntry {
    pub(crate) label: String,
    pub(crate) op: UndoOp,
}

/// Undo generations kept (each stack).
const UNDO_DEPTH: usize = 64;

pub(crate) fn push_capped(stack: &mut Vec<UndoEntry>, entry: UndoEntry) {
    stack.push(entry);
    if stack.len() > UNDO_DEPTH {
        stack.remove(0);
    }
}

/// What a finished transfer leaves on the undo/redo stacks.
pub(crate) enum Record {
    /// A fresh user action: onto the undo stack (clears redo).
    Fresh,
    /// Undoing (`to_redo`) or redoing the entry `label`; its inverse goes on
    /// the other stack. `as_placed`: the items came back from the Trash, so
    /// the inverse trashes them again (only if unchanged).
    Revert { label: String, to_redo: bool, as_placed: bool },
}

/// The undo op for what a transfer placed.
pub(crate) fn transfer_undo_op(kind: TransferKind, placed: Vec<Placed>, as_placed: bool) -> UndoOp {
    if placed.iter().any(|p| p.undo_steps.is_some()) && kind == TransferKind::Move && !as_placed {
        return UndoOp::Steps(transfer_undo_steps(kind, placed, as_placed));
    }
    if kind == TransferKind::Copy || as_placed {
        UndoOp::Placed(placed.into_iter().map(|p| (p.dest, p.stamp)).collect())
    } else {
        UndoOp::Moved(placed.into_iter().map(|p| (p.src, p.dest)).collect())
    }
}

fn transfer_undo_steps(kind: TransferKind, placed: Vec<Placed>, as_placed: bool) -> Vec<UndoStep> {
    placed.into_iter().flat_map(|p| {
        if kind == TransferKind::Copy || as_placed {
            vec![UndoStep::Trash { path: p.dest, stamp: p.stamp }]
        } else if let Some(steps) = p.undo_steps {
            steps
        } else {
            vec![UndoStep::Transfer { src: p.dest, dest: p.src, kind: TransferKind::Move, as_placed: false }]
        }
    }).collect()
}

// --- no-clobber primitives (macOS) ---

/// Prefix of staged, not-yet-published copies.
pub(crate) const STAGE_PREFIX: &str = ".folio-partial-";
/// Publish in-file progress at most every this many bytes per file.
const PROGRESS_STEP: u64 = 1 << 20;

fn next_serial() -> u64 {
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn c_path(p: &Path) -> std::io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(p.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL"))
}

fn cancelled_error() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled")
}

/// rename(2) that fails with `AlreadyExists` instead of replacing whatever is
/// at `to` — the kernel checks and renames in one step.
pub(crate) fn rename_excl(from: &Path, to: &Path) -> std::io::Result<()> {
    let (f, t) = (c_path(from)?, c_path(to)?);
    if unsafe { libc::renamex_np(f.as_ptr(), t.as_ptr(), libc::RENAME_EXCL) } == 0 {
        return Ok(());
    }
    let e = std::io::Error::last_os_error();
    // macOS refuses to rename a folder its owner can't write (even within the
    // same parent) — a read-only folder couldn't be copied (its staged copy
    // can't be published), moved or renamed. Like Finder, lend the owner
    // write permission for the rename and put the original mode back after.
    if e.raw_os_error() == Some(libc::EACCES) {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(md) = fs::symlink_metadata(from) {
            let mode = md.permissions().mode();
            if md.is_dir() && mode & 0o200 == 0 && fs::set_permissions(from, fs::Permissions::from_mode(mode | 0o200)).is_ok() {
                let r = unsafe { libc::renamex_np(f.as_ptr(), t.as_ptr(), libc::RENAME_EXCL) };
                let err = std::io::Error::last_os_error();
                let at = if r == 0 { to } else { from };
                let _ = fs::set_permissions(at, fs::Permissions::from_mode(mode));
                return if r == 0 { Ok(()) } else { Err(err) };
            }
        }
    }
    if e.raw_os_error() == Some(libc::ENOTSUP) {
        // Volumes without exclusive rename (some network/FAT disks): best effort.
        if fs::symlink_metadata(to).is_ok() {
            return Err(std::io::ErrorKind::AlreadyExists.into());
        }
        return fs::rename(from, to);
    }
    Err(e)
}

/// Rename without clobbering; a case-only change ("a" → "A", which "exists"
/// on case-insensitive APFS) goes via a hidden temporary name.
pub(crate) fn rename_no_clobber(from: &Path, to: &Path) -> std::io::Result<()> {
    let case_only = from != to
        && from.parent() == to.parent()
        && from.to_string_lossy().to_lowercase() == to.to_string_lossy().to_lowercase();
    if !case_only {
        return rename_excl(from, to);
    }
    let tmp = from.with_file_name(format!(".folio-rename-{}-{}", std::process::id(), next_serial()));
    rename_excl(from, &tmp)?;
    rename_excl(&tmp, to).inspect_err(|_| {
        let _ = rename_excl(&tmp, from);
    })
}

/// Put something at `dest` via `put` (which must fail with `AlreadyExists`
/// rather than overwrite). KeepBoth retries at "name 2.ext", "name 3.ext"…
/// Returns where it landed.
pub(crate) fn place(
    src: &Path,
    dest: &Path,
    policy: ConflictPolicy,
    locale: i18n::Locale,
    mut put: impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<PathBuf> {
    let mut k = 0;
    loop {
        let candidate = match (k, dest.file_name()) {
            (0, _) | (_, None) => dest.to_path_buf(),
            (k, Some(name)) => dest.with_file_name(keep_both_name(&name.to_string_lossy(), k)),
        };
        match put(&candidate) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists && policy == ConflictPolicy::KeepBoth && k < 10_000 => {
                k += 1
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists && policy == ConflictPolicy::Replace => {
                replace_existing(src, dest, locale, put)?;
                return Ok(candidate);
            }
            r => return r.map(|()| candidate),
        }
    }
}

fn replace_existing(
    src: &Path,
    dest: &Path,
    locale: i18n::Locale,
    mut put: impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let src_md = fs::symlink_metadata(src)?;
    let dest_md = fs::symlink_metadata(dest)?;
    let same_item = src_md.dev() == dest_md.dev() && src_md.ino() == dest_md.ino();
    let src_parent = src.parent().ok_or(ErrorKind::InvalidInput)?;
    if same_item || (dest_md.is_dir() && fs::canonicalize(src_parent)?.starts_with(fs::canonicalize(dest)?)) {
        return Err(io::Error::new(ErrorKind::InvalidInput, i18n::strings_for(locale).replace_self));
    }
    let dir = dest.parent().ok_or(ErrorKind::InvalidInput)?;
    let backup = loop {
        let backup = dir.join(format!(".folio-replace-{}-{}", std::process::id(), next_serial()));
        match rename_excl(dest, &backup) {
            Ok(()) => break backup,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    if let Err(err) = put(dest) {
        // A racing writer can occupy `dest`. Keep the backup intact and report
        // its location if restoring it would clobber that writer's item.
        rename_excl(&backup, dest).map_err(|rollback| {
            io::Error::other(i18n::fmt_replace_rollback_failed(locale, &backup.to_string_lossy(), &rollback))
        })?;
        return Err(err);
    }
    if trash_for_job(&backup).is_none() {
        remove_staged(&backup);
    }
    Ok(())
}

/// The `k`-th Finder-style alternative to `name`: "a.txt" → "a 2.txt",
/// "a 3.txt"…; an already-numbered "a 2.txt" continues at "a 3.txt".
pub(crate) fn keep_both_name(name: &str, k: u32) -> String {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, Some(e)),
        _ => (name, None),
    };
    let (base, start) = match stem.rsplit_once(' ') {
        Some((b, n)) if !b.is_empty() && !n.starts_with('0') => match n.parse::<u32>() {
            Ok(n) if n >= 2 => (b, n),
            _ => (stem, 1),
        },
        _ => (stem, 1),
    };
    let n = start.saturating_add(k);
    match ext {
        Some(e) => format!("{base} {n}.{e}"),
        None => format!("{base} {n}"),
    }
}

fn fsync_path(p: &Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let f = fs::File::open(p)?;
    if unsafe { libc::fsync(f.as_raw_fd()) } == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// fsync `dir`, then one F_FULLFSYNC so the drive's own cache reaches the
/// platter/flash too (plain fsync on macOS stops at the drive).
fn full_barrier(dir: &Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let f = fs::File::open(dir)?;
    if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_FULLFSYNC) } == -1
        && unsafe { libc::fsync(f.as_raw_fd()) } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

// --- test hooks (compiled out of the app) ---

#[cfg(test)]
thread_local! {
    /// Treat every move as crossing volumes (copy + verified delete).
    pub(crate) static TEST_FORCE_EXDEV: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Never clone (forces real byte copies, so progress/cancel are visible).
    pub(crate) static TEST_NO_CLONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Runs after a copy-based move's copy is published, before sources go.
    pub(crate) static TEST_BEFORE_DELETE: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
    /// Undo "trashes" into this folder instead of the real Trash.
    pub(crate) static TEST_TRASH: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

#[cfg(test)]
fn hook_force_exdev() -> bool {
    TEST_FORCE_EXDEV.get()
}
#[cfg(not(test))]
fn hook_force_exdev() -> bool {
    false
}
#[cfg(test)]
fn hook_no_clone() -> bool {
    TEST_NO_CLONE.get()
}
#[cfg(not(test))]
fn hook_no_clone() -> bool {
    false
}
#[cfg(test)]
fn hook_before_delete() {
    TEST_BEFORE_DELETE.with(|h| {
        if let Some(f) = h.borrow().as_ref() {
            f()
        }
    });
}
#[cfg(not(test))]
fn hook_before_delete() {}

// --- copying ---

/// Settings shared by every file of one transfer (Sync: files copy in parallel).
pub(crate) struct CopyCtx<'a> {
    pub(crate) prog: &'a JobProgress,
    /// Try APFS clones (instant, no extra space) before copying bytes.
    pub(crate) clone: bool,
    /// fsync everything written (moves, before their sources are deleted).
    pub(crate) durable: bool,
}

/// A source entry as a copy-based move read it.
#[derive(Clone, PartialEq, Eq, Debug, Hash)]
pub(crate) struct SrcStamp {
    path: PathBuf,
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
    is_dir: bool,
}

impl SrcStamp {
    fn of(path: &Path, md: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        SrcStamp {
            path: path.to_path_buf(),
            dev: md.dev() as u64,
            ino: md.ino(),
            size: md.size(),
            mtime: (md.mtime(), md.mtime_nsec()),
            ctime: (md.ctime(), md.ctime_nsec()),
            is_dir: md.is_dir(),
        }
    }
}

/// Small pool for copying a folder's files side by side (small-file-heavy
/// trees are latency-bound, not bandwidth-bound).
fn copy_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .thread_name(|i| format!("folio-copy-{i}"))
            .build()
            .expect("copy thread pool")
    })
}

/// copyfile's per-file callback state: in-file progress and cancel.
struct CopyStatus<'a> {
    prog: &'a JobProgress,
    /// Bytes of this file already added to `prog.done`.
    counted: u64,
}

extern "C" fn copy_status_cb(
    what: libc::c_int,
    stage: libc::c_int,
    state: libc::copyfile_state_t,
    _src: *const libc::c_char,
    _dst: *const libc::c_char,
    ctx: *mut libc::c_void,
) -> libc::c_int {
    // SAFETY: ctx is the `CopyStatus` that `copy_file` keeps alive across the call.
    let st = unsafe { &mut *(ctx as *mut CopyStatus) };
    if st.prog.cancel.load(Ordering::Relaxed) {
        return libc::COPYFILE_QUIT;
    }
    if what == libc::COPYFILE_COPY_DATA && stage == libc::COPYFILE_PROGRESS {
        let mut copied: libc::off_t = 0;
        let ok = unsafe {
            libc::copyfile_state_get(
                state,
                libc::COPYFILE_STATE_COPIED as u32,
                &mut copied as *mut libc::off_t as *mut libc::c_void,
            )
        } == 0;
        let copied = copied.max(0) as u64;
        if ok && copied >= st.counted + PROGRESS_STEP {
            st.prog.done.fetch_add(copied - st.counted, Ordering::Relaxed);
            st.counted = copied;
        }
    }
    libc::COPYFILE_CONTINUE
}

/// Copy one regular file to `dst` (which must not exist) with all metadata,
/// cloning where the volume can. Progress lands inside the file and a cancel
/// stops it within a chunk.
fn copy_file(src: &Path, dst: &Path, len: u64, cx: &CopyCtx) -> std::io::Result<()> {
    let (s, d) = (c_path(src)?, c_path(dst)?);
    let mut status = CopyStatus { prog: cx.prog, counted: 0 };
    let mut flags = libc::COPYFILE_METADATA | libc::COPYFILE_DATA | libc::COPYFILE_EXCL | libc::COPYFILE_NOFOLLOW_SRC;
    if cx.clone {
        flags |= libc::COPYFILE_CLONE;
    }
    // SAFETY: the state is freed before returning; the callback context
    // outlives the copyfile call.
    let (rc, err) = unsafe {
        let state = libc::copyfile_state_alloc();
        libc::copyfile_state_set(state, libc::COPYFILE_STATE_STATUS_CB as u32, copy_status_cb as *const libc::c_void);
        libc::copyfile_state_set(
            state,
            libc::COPYFILE_STATE_STATUS_CTX as u32,
            &mut status as *mut CopyStatus as *const libc::c_void,
        );
        let rc = libc::copyfile(s.as_ptr(), d.as_ptr(), state, flags);
        let err = std::io::Error::last_os_error();
        libc::copyfile_state_free(state);
        (rc, err)
    };
    if rc != 0 {
        if cx.prog.cancel.load(Ordering::Relaxed) || err.raw_os_error() == Some(libc::ECANCELED) {
            return Err(cancelled_error());
        }
        return Err(err);
    }
    // Clones (and small files) report no progress; count the rest now.
    cx.prog.done.fetch_add(len.saturating_sub(status.counted), Ordering::Relaxed);
    if cx.durable {
        fsync_path(dst)?;
    }
    Ok(())
}

/// Give a copied folder its source's xattrs, ACL, mode, flags and dates —
/// after its children are written, so their arrival doesn't bump the mtime.
fn copy_dir_metadata(src: &Path, dst: &Path, md: &fs::Metadata) {
    let (Ok(s), Ok(d)) = (c_path(src), c_path(dst)) else { return };
    // SAFETY: plain C call on NUL-terminated paths.
    unsafe {
        libc::copyfile(s.as_ptr(), d.as_ptr(), std::ptr::null_mut(), libc::COPYFILE_METADATA | libc::COPYFILE_NOFOLLOW);
    }
    set_dates(dst, md);
}

/// Give `dst` the access/modification dates in `md`.
fn set_dates(dst: &Path, md: &fs::Metadata) {
    use std::os::unix::fs::MetadataExt;
    let Ok(d) = c_path(dst) else { return };
    let ts = [
        libc::timespec { tv_sec: md.atime(), tv_nsec: md.atime_nsec() },
        libc::timespec { tv_sec: md.mtime(), tv_nsec: md.mtime_nsec() },
    ];
    // SAFETY: plain C call on a NUL-terminated path.
    unsafe { libc::utimensat(libc::AT_FDCWD, d.as_ptr(), ts.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
}

/// clonefile keeps files' dates but stamps every cloned folder "now": put
/// the source folders' dates back, children before parents.
fn fix_cloned_dir_dates(src: &Path, dst: &Path, md: &fs::Metadata) {
    for e in fs::read_dir(src).into_iter().flatten().flatten() {
        if let Some(m) = e.metadata().ok().filter(|m| m.is_dir()) {
            fix_cloned_dir_dates(&e.path(), &dst.join(e.file_name()), &m);
        }
    }
    set_dates(dst, md);
}

/// Copy one entry of any kind to `dst` (which must not exist), keeping
/// symlinks as symlinks. A move passes `manifest` to record each source as
/// it was read. Sockets/FIFOs/devices are skipped (a move leaves them).
fn copy_entry(
    src: &Path,
    dst: &Path,
    cx: &CopyCtx,
    manifest: Option<&Mutex<Vec<SrcStamp>>>,
) -> std::io::Result<()> {
    if cx.prog.cancel.load(Ordering::Relaxed) {
        return Err(cancelled_error());
    }
    let md = fs::symlink_metadata(src)?;
    let ft = md.file_type();
    if ft.is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(src)?, dst)?;
    } else if ft.is_dir() {
        copy_dir(src, dst, &md, cx, manifest)?;
    } else if ft.is_file() {
        copy_file(src, dst, md.len(), cx)?;
    } else {
        return Ok(());
    }
    if let Some(m) = manifest {
        m.lock().unwrap_or_else(|e| e.into_inner()).push(SrcStamp::of(src, &md));
    }
    Ok(())
}

fn copy_dir(
    src: &Path,
    dst: &Path,
    md: &fs::Metadata,
    cx: &CopyCtx,
    manifest: Option<&Mutex<Vec<SrcStamp>>>,
) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    // Owner-writable while filling; the real mode comes with the metadata.
    fs::DirBuilder::new().mode(0o700).create(dst)?;
    let mut files = Vec::new();
    for e in fs::read_dir(src)? {
        let e = e?;
        let (from, to) = (e.path(), dst.join(e.file_name()));
        if e.file_type()?.is_file() {
            files.push((from, to));
        } else {
            copy_entry(&from, &to, cx, manifest)?;
        }
    }
    if files.len() > 1 {
        copy_pool().install(|| files.par_iter().try_for_each(|(f, t)| copy_entry(f, t, cx, manifest)))?;
    } else {
        for (f, t) in &files {
            copy_entry(f, t, cx, manifest)?;
        }
    }
    copy_dir_metadata(src, dst, md);
    if cx.durable {
        fsync_path(dst)?;
    }
    Ok(())
}

/// Copy `src` to the staged path. A folder copy (not a move) first tries one
/// `clonefile` of the whole tree — instant on APFS, all metadata kept — and
/// otherwise walks. Returns whether it was cloned whole.
pub(crate) fn copy_item(
    src: &Path,
    staged: &Path,
    cx: &CopyCtx,
    manifest: Option<&Mutex<Vec<SrcStamp>>>,
) -> std::io::Result<bool> {
    validate_copy_destination(src, staged.parent().ok_or(std::io::ErrorKind::InvalidInput)?, cx.prog.locale)?;
    const CLONE_NOFOLLOW: u32 = 0x0001;
    let md = fs::symlink_metadata(src)?;
    if cx.clone && manifest.is_none() && md.is_dir() {
        let (s, d) = (c_path(src)?, c_path(staged)?);
        if unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), CLONE_NOFOLLOW) } == 0 {
            fix_cloned_dir_dates(src, staged, &md);
            return Ok(true);
        }
        // Another volume, or no clone support: copy file by file instead.
        remove_staged(staged);
    }
    copy_entry(src, staged, cx, manifest).map(|()| false)
}

/// A hidden staging name beside the final destination.
fn staged_path(dir: &Path, name: &std::ffi::OsStr) -> PathBuf {
    let mut n = name.to_string_lossy().into_owned();
    // Stay well under NAME_MAX (255 bytes) with the prefix added.
    while n.len() > 200 {
        n.pop();
    }
    dir.join(format!("{STAGE_PREFIX}{}-{}-{n}", std::process::id(), next_serial()))
}

/// Delete a staged (never published) item, even one whose folders already
/// took on read-only modes.
pub(crate) fn remove_staged(p: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(md) = fs::symlink_metadata(p) else { return };
    if !md.is_dir() {
        let _ = fs::remove_file(p);
        return;
    }
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        let _ = fs::set_permissions(&d, fs::Permissions::from_mode(0o700));
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(e.path());
            }
        }
    }
    let _ = fs::remove_dir_all(p);
}

/// Remove partials a crashed run left in `dir`: a day since their last
/// status change, and not from a process that's still alive.
pub(crate) fn sweep_stale_partials(dir: &Path) {
    use std::os::unix::fs::MetadataExt;
    let day_ago = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64 - 86_400)
        .unwrap_or(0);
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(rest) = name.strip_prefix(STAGE_PREFIX) else { continue };
        let pid: i32 = rest.split('-').next().and_then(|p| p.parse().ok()).unwrap_or(0);
        let alive = pid > 0 && (pid as u32 == std::process::id() || unsafe { libc::kill(pid, 0) } == 0);
        if !alive && fs::symlink_metadata(e.path()).is_ok_and(|m| m.ctime() < day_ago) {
            remove_staged(&e.path());
        }
    }
}

/// Add the bytes under `p` to `prog.total` as they're found (runs beside the
/// copy, so copying starts at once instead of after a full pre-walk).
fn add_sizes(p: &Path, prog: &JobProgress, stop: &AtomicBool) {
    let mut stack = vec![p.to_path_buf()];
    while let Some(p) = stack.pop() {
        if stop.load(Ordering::Relaxed) || prog.cancel.load(Ordering::Relaxed) {
            return;
        }
        match fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => {
                stack.extend(fs::read_dir(&p).into_iter().flatten().flatten().map(|e| e.path()));
            }
            Ok(m) if m.is_file() => {
                prog.total.fetch_add(m.len(), Ordering::Relaxed);
            }
            _ => {}
        }
    }
}

/// Fingerprint the tree at `p` (symlinks not followed).
pub(crate) fn tree_stamp(p: &Path) -> TreeStamp {
    let mut s = TreeStamp { complete: true, ..TreeStamp::default() };
    let mut stack = vec![p.to_path_buf()];
    while let Some(entry) = stack.pop() {
        let Ok(m) = fs::symlink_metadata(&entry) else { s.complete = false; continue };
        let relative = entry.strip_prefix(p).expect("entry under snapshot root");
        {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            SrcStamp::of(relative, &m).hash(&mut h);
            s.digest = s.digest.wrapping_add(h.finish());
            s.items += 1;
        }
        if m.is_dir() {
            match fs::read_dir(&entry) {
                Ok(entries) => for entry in entries {
                    match entry {
                        Ok(entry) => stack.push(entry.path()),
                        Err(_) => s.complete = false,
                    }
                },
                Err(_) => s.complete = false,
            }
        } else if m.is_file() {
            s.bytes += m.len();
        }
    }
    s
}

#[derive(Default)]
struct SourceCleanup {
    changed: usize,
    removed: Vec<PathBuf>,
    errors: Vec<String>,
}

/// Check before deleting children (which change their parents' dates).
/// Keep an exact list of successful removals for partial-move undo.
fn delete_moved_sources(manifest: Vec<SrcStamp>, locale: i18n::Locale) -> SourceCleanup {
    // Check everything first: deleting a child touches its folder's dates.
    let mut result = SourceCleanup::default();
    let mut doomed = Vec::new();
    for s in manifest {
        match fs::symlink_metadata(&s.path) {
            Ok(m) if SrcStamp::of(&s.path, &m) == s => doomed.push(s),
            Ok(_) => result.changed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => result.removed.push(s.path),
            Err(e) => result.errors.push(i18n::fmt_inspect_failed(locale, &path_label(&s.path), &e)),
        }
    }
    doomed.sort_by_key(|s| std::cmp::Reverse(s.path.components().count()));
    for s in doomed {
        // A folder that kept a changed child (or gained one) stays.
        match if s.is_dir { fs::remove_dir(&s.path) } else { fs::remove_file(&s.path) } {
            Ok(()) => result.removed.push(s.path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => result.removed.push(s.path),
            Err(e) => result.errors.push(i18n::fmt_remove_failed(locale, &path_label(&s.path), &e)),
        }
    }
    result
}

fn place_error(locale: i18n::Locale, kind: TransferKind, src: &Path, dest: &Path, e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::AlreadyExists {
        i18n::fmt_transfer_conflict(locale, &path_label(dest))
    } else {
        i18n::fmt_file_placement_error(locale, kind == TransferKind::Move, &path_label(src), e)
    }
}

/// Copy one item through a staged sibling and publish it; for a move, then
/// retire the sources. Ok: what was placed plus a note (originals kept).
/// Err(None): cancelled.
fn transfer_by_copy(
    src: &Path,
    dest: &Path,
    kind: TransferKind,
    policy: ConflictPolicy,
    cx: &CopyCtx,
    swept: &mut HashSet<PathBuf>,
) -> Result<(Placed, Option<String>), Option<String>> {
    let locale = cx.prog.locale;
    let (Some(dir), Some(name)) = (dest.parent(), dest.file_name()) else {
        return Err(Some(i18n::fmt_copy_failed(locale, &path_label(src))));
    };
    if swept.insert(dir.to_path_buf()) {
        sweep_stale_partials(dir);
    }
    // Fast path only — the publish below is what actually guarantees it.
    if policy == ConflictPolicy::Skip && fs::symlink_metadata(dest).is_ok() {
        return Err(Some(i18n::fmt_transfer_conflict(locale, &path_label(dest))));
    }
    let staged = staged_path(dir, name);
    let manifest = (kind == TransferKind::Move).then(|| Mutex::new(Vec::new()));
    let cloned = match copy_item(src, &staged, cx, manifest.as_ref()) {
        Ok(c) => c,
        Err(e) => {
            remove_staged(&staged);
            if cx.prog.cancel.load(Ordering::Relaxed) || e.kind() == std::io::ErrorKind::Interrupted {
                return Err(None);
            }
            return Err(Some(i18n::fmt_file_placement_error(locale, false, &path_label(src), &e)));
        }
    };
    let dest = match place(src, dest, policy, locale, |d| rename_excl(&staged, d)) {
        Ok(d) => d,
        Err(e) => {
            remove_staged(&staged);
            return Err(Some(place_error(locale, TransferKind::Copy, src, dest, &e)));
        }
    };
    let mut note = None;
    let mut undo_steps = None;
    if let Some(m) = manifest {
        let manifest = m.into_inner().unwrap_or_else(|e| e.into_inner());
        let mut removed = Vec::new();
        // The copy must be on disk before any original goes.
        if let Err(e) = full_barrier(dir) {
            note = Some(i18n::fmt_copy_to_disk_failed(locale, &path_label(src), &e));
        } else {
            hook_before_delete();
            let cleanup = delete_moved_sources(manifest, locale);
            removed = cleanup.removed;
            if !cleanup.errors.is_empty() {
                note = Some(i18n::fmt_cleanup_failed(locale, &path_label(src), &cleanup.errors[0], cleanup.errors.len()));
                if cleanup.changed > 0 {
                    note.as_mut().unwrap().push_str(i18n::strings_for(locale).move_sources_retained);
                }
            } else if cleanup.changed > 0 {
                note = Some(i18n::fmt_move_source_changed(locale, &path_label(src)));
            }
        }
        if !removed.iter().any(|path| path == src) {
            // Restore only subtrees actually removed, never replace retained
            // or edited originals. Leave the destination intact until every
            // restoration succeeds; its snapshot is checked before trashing.
            removed.sort_by_key(|path| path.components().count());
            let mut roots: Vec<PathBuf> = Vec::new();
            for path in removed {
                if !roots.iter().any(|root| path.starts_with(root)) { roots.push(path); }
            }
            let snapshot = tree_stamp(&dest);
            let mut steps = vec![UndoStep::Check { path: dest.clone(), stamp: snapshot.clone() }];
            steps.extend(roots.into_iter().map(|path| UndoStep::Transfer {
                src: dest.join(path.strip_prefix(src).expect("removed source entry")),
                dest: path,
                kind: TransferKind::Copy,
                as_placed: false,
            }));
            steps.push(UndoStep::Trash { path: dest.clone(), stamp: Some(snapshot) });
            undo_steps = Some(steps);
        }
    }
    let stamp = (kind == TransferKind::Copy || cloned).then(|| tree_stamp(&dest));
    if cloned {
        cx.prog.done.fetch_add(stamp.as_ref().map_or(0, |s| s.bytes), Ordering::Relaxed);
    }
    Ok((Placed { src: src.to_path_buf(), dest, stamp, undo_steps }, note))
}

/// Run a batch that shares one conflict policy.
pub(crate) fn run_transfer(
    pairs: &[(PathBuf, PathBuf)],
    kind: TransferKind,
    policy: ConflictPolicy,
    prog: &JobProgress,
) -> TransferOutcome {
    let items: Vec<_> = pairs.iter().map(|(src, dest)| TransferItem {
        src: src.clone(), dest: dest.clone(), policy,
    }).collect();
    run_transfer_plan(&items, kind, prog)
}

/// Process items in plan order, including when a move falls back to copying.
pub(crate) fn run_transfer_plan(items: &[TransferItem], kind: TransferKind, prog: &JobProgress) -> TransferOutcome {
    let mut placed = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let force_exdev = hook_force_exdev();
    let cx = CopyCtx { prog, clone: !hook_no_clone(), durable: kind == TransferKind::Move };
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let mut sizing = false;
        let mut swept = HashSet::new();
        for (i, TransferItem { src, dest, policy }) in items.iter().enumerate() {
            if prog.cancel.load(Ordering::Relaxed) {
                break;
            }
            if let Err(e) = dest.parent().ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))
                .and_then(|dir| validate_copy_destination(src, dir, prog.locale))
            {
                notes.push(place_error(prog.locale, kind, src, dest, &e));
                continue;
            }
            let result = if kind == TransferKind::Move && !force_exdev {
                match place(src, dest, *policy, prog.locale, |d| rename_excl(src, d)) {
                    Ok(d) => Some(Ok((Placed { src: src.clone(), dest: d, stamp: None, undo_steps: None }, None))),
                    Err(e) if e.raw_os_error() == Some(libc::EXDEV) => None,
                    Err(e) => Some(Err(Some(place_error(prog.locale, kind, src, dest, &e)))),
                }
            } else {
                None
            };
            let result = result.unwrap_or_else(|| {
                if !sizing {
                    sizing = true;
                    let stop = &stop;
                    scope.spawn(move || {
                        add_sizes(src, prog, stop);
                        for item in &items[i + 1..] {
                            if stop.load(Ordering::Relaxed) || prog.cancel.load(Ordering::Relaxed) {
                                break;
                            }
                            if kind == TransferKind::Copy || force_exdev || crosses_devices(item) {
                                add_sizes(&item.src, prog, stop);
                            }
                        }
                    });
                }
                transfer_by_copy(src, dest, kind, *policy, &cx, &mut swept)
            });
            match result {
                Ok((p, note)) => {
                    // A later replacement may have displaced an earlier item
                    // in this batch. Only the current occupant can be undone here.
                    if *policy == ConflictPolicy::Replace {
                        placed.retain(|prior: &Placed| prior.dest != p.dest);
                    }
                    placed.push(p);
                    notes.extend(note);
                }
                Err(Some(e)) => notes.push(e),
                Err(None) => break,
            }
        }
        stop.store(true, Ordering::Relaxed);
    });
    let err = match notes.len() {
        0 => None,
        1 => notes.pop(),
        n => Some(i18n::fmt_additional_errors(prog.locale, &notes[0], n - 1)),
    };
    TransferOutcome { placed, err }
}

/// Estimate which later moves need copying for the progress counter. The
/// exclusive rename still decides whether to use the copy path.
fn crosses_devices(item: &TransferItem) -> bool {
    let src = fs::symlink_metadata(&item.src);
    let dest_dir = item.dest.parent().and_then(|dir| fs::metadata(dir).ok());
    matches!((src, dest_dir), (Ok(src), Some(dir)) if src.dev() != dir.dev())
}

// --- undo helpers ---

/// Reverse a partial move in dependency order. Stop on the first failure:
/// the complete destination must survive a failed restoration. Inverses of
/// completed steps are retained, so partial undo/redo remains reversible.
pub(crate) fn reverse_steps(steps: Vec<UndoStep>, prog: &JobProgress) -> (Vec<UndoStep>, Option<String>) {
    let mut inverse = Vec::new();
    let strings = i18n::strings_for(prog.locale);
    for step in steps {
        if prog.cancel.load(Ordering::Relaxed) {
            return (inverse, Some(strings.undo_cancelled.into()));
        }
        let (mut back, err) = match step {
            UndoStep::Check { path, stamp } => {
                if !stamp.complete || tree_stamp(&path) != stamp {
                    return (inverse, Some(i18n::fmt_restore_source_changed(prog.locale, &path_label(&path))));
                }
                (Vec::new(), None)
            }
            UndoStep::Transfer { src, dest, kind, as_placed } => {
                let mut out = run_transfer(&[(src, dest)], kind, ConflictPolicy::Skip, prog);
                if as_placed {
                    for p in &mut out.placed { p.stamp = Some(tree_stamp(&p.dest)); }
                }
                let err = out.err.or_else(|| out.placed.is_empty().then(|| strings.restore_failed.into()));
                (transfer_undo_steps(kind, out.placed, as_placed), err)
            }
            UndoStep::Trash { path, stamp } => {
                let label = path_label(&path);
                let (trashed, _) = trash_unchanged(vec![(path, stamp)]);
                let err = trashed.is_empty().then(|| i18n::fmt_undo_trash_failed(prog.locale, &label));
                let back = trashed.into_iter().map(|(dest, src)| UndoStep::Transfer {
                    src, dest, kind: TransferKind::Move, as_placed: true,
                }).collect();
                (back, err)
            }
        };
        back.extend(inverse);
        inverse = back;
        if err.is_some() { return (inverse, err); }
    }
    (inverse, None)
}

/// Move `path` to the Trash; returns where it landed there (for undo).
pub(crate) fn trash_path(path: &Path) -> Option<PathBuf> {
    let ns_path = NSString::from_str(&path.to_string_lossy());
    let url = NSURL::fileURLWithPath(&ns_path);
    let fm = NSFileManager::defaultManager();
    let mut out = None;
    fm.trashItemAtURL_resultingItemURL_error(&url, Some(&mut out)).ok()?;
    Some(out.and_then(|u| u.path()).map(|p| PathBuf::from(p.to_string())).unwrap_or_default())
}

#[cfg(test)]
fn trash_for_job(path: &Path) -> Option<PathBuf> {
    let dir = TEST_TRASH.with(|t| t.borrow().clone())?;
    let to = dir.join(format!("{}-{}", next_serial(), path.file_name()?.to_string_lossy()));
    rename_excl(path, &to).ok().map(|()| to)
}
#[cfg(not(test))]
fn trash_for_job(path: &Path) -> Option<PathBuf> {
    trash_path(path)
}

/// Trash the items still as they were placed. Returns (original, where it
/// went) for what was trashed, and the items left alone as changed since.
pub(crate) fn trash_unchanged(items: Vec<(PathBuf, Option<TreeStamp>)>) -> (Vec<(PathBuf, PathBuf)>, Vec<PathBuf>) {
    let (mut trashed, mut changed) = (Vec::new(), Vec::new());
    for (p, stamp) in items {
        if fs::symlink_metadata(&p).is_err() {
            continue;
        }
        if !stamp.is_some_and(|s| s.complete && tree_stamp(&p) == s) {
            changed.push(p);
            continue;
        }
        if let Some(t) = trash_for_job(&p).filter(|t| !t.as_os_str().is_empty()) {
            trashed.push((p, t));
        }
    }
    (trashed, changed)
}

/// Rename each (original, now) back to its original name — via hidden
/// temporary names, so a batch that swapped names reverts cleanly — never
/// clobbering. Returns the pairs that went back.
pub(crate) fn revert_renames(pairs: &[(PathBuf, PathBuf)]) -> Vec<(PathBuf, PathBuf)> {
    let mut staged = Vec::new();
    for (from, to) in pairs.iter().rev() {
        if fs::symlink_metadata(to).is_err() {
            continue;
        }
        let tmp = to.with_file_name(format!(".folio-undo-{}-{}", std::process::id(), next_serial()));
        if rename_excl(to, &tmp).is_ok() {
            staged.push((tmp, from, to));
        }
    }
    let mut done = Vec::new();
    for (tmp, from, to) in staged {
        if rename_excl(&tmp, from).is_ok() {
            done.push((from.clone(), to.clone()));
        } else {
            let _ = rename_excl(&tmp, to);
        }
    }
    done
}
