use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime};

use chrono::{DateTime, Local};
use gpui::{Context, div, prelude::*, rgb, ScrollHandle, UniformListScrollHandle, Window};

use crate::i18n;
use crate::app::Folio;
use crate::config::home_dir;
use crate::fs_listing::{DirSig, sort_entries};
use crate::fs_ops::{TransferItem, TransferKind};
use crate::prefs::prefs;
use crate::preview::FileInfo;
use crate::sftp::SftpServer;
use crate::templates::NewFileKind;
use crate::theme::{Theme, theme};

// Default column widths for the main listing; all are user-resizable.
pub(crate) const ICON_W: f32 = 18.0;
const MIN_COL_W: f32 = 50.0;

// Command-palette result row height, and how many show before scrolling.
pub(crate) const PALETTE_ROW_H: f32 = 26.0;
pub(crate) const PALETTE_MAX_ROWS: usize = 7;
/// Sidebar width; also the left edge of the content/canvas area.
pub(crate) const SIDEBAR_W: f32 = 220.0;
/// Sidebar width when collapsed to an icon-only rail.
pub(crate) const SIDEBAR_COLLAPSED_W: f32 = 52.0;
/// Height of the custom titlebar strip (the OS titlebar is transparent, so this
/// colored bar sits behind the traffic lights).
pub(crate) const TITLEBAR_H: f32 = 34.0;
/// Tab strip row height.
pub(crate) const TAB_H: f32 = 30.0;
/// Fixed list-row height (so marquee selection can map y-coordinates to rows).
pub(crate) const ROW_H: f32 = 24.0;
/// Overlay scrollbar: stays solid this long after the last scroll…
pub(crate) const SCROLLBAR_LINGER: f32 = 1.0;
/// …then fades out over this long (seconds).
pub(crate) const SCROLLBAR_FADE: f32 = 0.35;
/// Duration of the pane split open/close animation.
pub(crate) const SPLIT_ANIM_MS: u64 = 220;
/// Red used for an invalid rename (field border/text + the reason pill).
pub(crate) const RENAME_ERR_COLOR: u32 = 0xef4444;

/// True while a *tab* is being dragged (gpui only exposes "some drag is
/// active", and the file-drop highlight must not appear during tab drags).
/// Set by the chip's drag constructor; cleared on drop or when the drag ends.
pub(crate) static TAB_DRAG_LIVE: AtomicBool = AtomicBool::new(false);
pub(crate) static FOLDER_DRAG_LIVE: AtomicBool = AtomicBool::new(false);
pub(crate) static DIR_DRAG_LIVE: AtomicBool = AtomicBool::new(false);

pub(crate) fn clear_drag_flags() {
    TAB_DRAG_LIVE.store(false, Ordering::Relaxed);
    FOLDER_DRAG_LIVE.store(false, Ordering::Relaxed);
    DIR_DRAG_LIVE.store(false, Ordering::Relaxed);
}

/// The four resizable columns of the main listing.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Column {
    Name,
    Kind,
    Date,
    Size,
}

impl Column {
    pub(crate) fn label(self) -> &'static str {
        let strings = i18n::s();
        match self {
            Self::Name => strings.name,
            Self::Kind => strings.kind,
            Self::Date => strings.date_modified,
            Self::Size => strings.size,
        }
    }

    pub(crate) fn key(self) -> usize {
        match self {
            Column::Name => 0,
            Column::Kind => 1,
            Column::Date => 2,
            Column::Size => 3,
        }
    }
}

/// Current pixel widths of each column.
#[derive(Clone, Copy)]
pub(crate) struct ColumnWidths {
    pub(crate) name: f32,
    pub(crate) kind: f32,
    pub(crate) date: f32,
    pub(crate) size: f32,
}

impl Default for ColumnWidths {
    fn default() -> Self {
        Self {
            name: 320.0,
            kind: 165.0,
            date: 185.0,
            size: 90.0,
        }
    }
}

impl ColumnWidths {
    pub(crate) fn get(&self, col: Column) -> f32 {
        match col {
            Column::Name => self.name,
            Column::Kind => self.kind,
            Column::Date => self.date,
            Column::Size => self.size,
        }
    }

    /// Lay the preferred widths out in a pane whose rows are `avail` px wide.
    /// Name takes whatever is left (Finder / File Pilot style). When that would
    /// squeeze it below a readable minimum, the other columns shrink toward
    /// their minimums; past that every column keeps its minimum and the list
    /// scrolls sideways, so all columns stay reachable in a tiny pane. An
    /// unmeasured pane (`avail` ≤ 0, first frame) gets the preferences as-is.
    pub(crate) fn fit(self, avail: f32) -> ColumnWidths {
        const NAME_MIN: f32 = 180.0;
        if avail <= 0.0 {
            return self;
        }
        let pref = [self.kind, self.date, self.size];
        let min = [70.0f32.min(self.kind), 110.0f32.min(self.date), 60.0f32.min(self.size)];
        {
            let visible = [true, true, true];
            let pick = |v: [f32; 3]| (0..3).filter(|&i| visible[i]).map(|i| v[i]).sum::<f32>();
            let (pref_sum, min_sum) = (pick(pref), pick(min));
            let mut out = [0.0f32; 3];
            if avail - pref_sum >= NAME_MIN {
                for i in 0..3 {
                    out[i] = if visible[i] { pref[i] } else { 0.0 };
                }
            } else if avail - min_sum >= NAME_MIN {
                // Shrink each visible column in proportion to its give.
                let need = NAME_MIN - (avail - pref_sum);
                let give = (pref_sum - min_sum).max(1.0);
                for i in 0..3 {
                    out[i] = if visible[i] { pref[i] - (pref[i] - min[i]) * need / give } else { 0.0 };
                }
            } else {
                // Too narrow: everything at its minimum; the rest scrolls.
                return ColumnWidths { name: NAME_MIN, kind: min[0], date: min[1], size: min[2] };
            }
            let rest: f32 = out.iter().sum();
            ColumnWidths { name: avail - rest, kind: out[0], date: out[1], size: out[2] }
        }
    }

    pub(crate) fn set(&mut self, col: Column, w: f32) {
        let w = w.max(MIN_COL_W);
        match col {
            Column::Name => self.name = w,
            Column::Kind => self.kind = w,
            Column::Date => self.date = w,
            Column::Size => self.size = w,
        }
    }
}

/// An in-progress column drag.
#[derive(Clone, Copy)]
pub(crate) struct Resize {
    /// The pane whose columns are being resized.
    pub(crate) pane: usize,
    /// The column whose preferred width the drag changes.
    pub(crate) col: Column,
    pub(crate) start_x: f32,
    pub(crate) start_w: f32,
    /// +1 grows `col` with the drag; -1 shrinks it (dragging Name's edge,
    /// since Name just fills what the other columns leave).
    pub(crate) sign: f32,
    /// The column on the other side of the dragged boundary and its starting
    /// width: it gives up what `col` gains, so the boundary tracks the cursor.
    pub(crate) partner: Option<(Column, f32)>,
}

/// An in-progress scrollbar-thumb drag (which pane's list is being scrolled).
#[derive(Clone, Copy)]
pub(crate) struct ScrollDrag {
    pub(crate) pane: usize,
    pub(crate) start_y: f32,
    pub(crate) start_scrolled: f32,
}

/// Reserved cache keys for the shared generic folder and file icons.
pub(crate) const FOLDER_KEY: &str = "\u{0}folder";
pub(crate) const FILE_KEY: &str = "\u{0}file";

/// What activating a command-palette item does.
/// One entry in the palette's ⌘K actions panel.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum PaletteAction {
    /// Open the item (navigate into a dir / launch a file's default app).
    Open,
    /// Navigate to the file's enclosing folder and select it.
    RevealFolio,
    /// Open the folder (or the file's folder) in a new tab.
    OpenNewTab,
    /// Reveal in Finder.
    RevealFinder,
    /// Copy the full path to the clipboard.
    CopyPath,
}

#[derive(Clone)]
pub(crate) enum Action {
    /// Open a path (navigate into it if a dir, else open the file).
    Open(PathBuf, bool),
    /// Copy the current directory's path to the clipboard.
    CopyDir,
    /// Open the Settings window.
    OpenSettings,
    NewFolder,
    NewFromTemplate(NewFileKind),
    NewCustomFile,
    /// Inert (e.g. "path not found").
    None,
}

/// An open right-click context menu: where it sits, and the entry it targets
/// (None when invoked on empty space).
/// A right-click menu action, invoked with full app access so any existing
/// method (rename needs the window, most need `cx`) can back a menu row.
type MenuOp = Rc<dyn Fn(&mut Folio, &mut Window, &mut Context<Folio>)>;

/// One entry in the (data-driven) right-click menu. The whole tree is built
/// once when the menu opens and stored on [`ContextMenu`]; rendering, hover
/// flyouts, and keyboard navigation all walk this data — no per-view closures.
pub(crate) enum MenuNode {
    Item {
        label: String,
        /// Right-aligned dim hint — only FIXED shortcuts ("⌫", "␣", "↩").
        hint: Option<&'static str>,
        icon_app: Option<PathBuf>,
        /// Leading color dot (Finder tag colors).
        dot: Option<u32>,
        /// Leading ✓ (e.g. the item is already in that group).
        checked: bool,
        /// Destructive — rendered red (Move to Trash, Delete from Server).
        danger: bool,
        on: MenuOp,
    },
    /// A flyout submenu: opens beside the root on hover (or → / ↩).
    Sub { label: String, items: Vec<MenuNode> },
    Sep,
    /// Inert explanatory row ("No applications").
    Disabled(String),
}

impl MenuNode {
    /// Rows the highlight can land on (items and submenu parents).
    fn selectable(&self) -> bool {
        matches!(self, MenuNode::Item { .. } | MenuNode::Sub { .. })
    }

    /// Fixed row heights so the flyout's vertical offset is exact.
    fn height(&self) -> f32 {
        match self {
            MenuNode::Sep => 9.0,
            _ => MENU_ROW_H,
        }
    }
}

/// Where the context menu's panels go (window coords). The root's spot
/// depends only on its own size — never on the flyout — and the flyout's
/// offset is relative to the root's top.
#[derive(Debug, PartialEq)]
pub(crate) struct MenuLayout {
    pub(crate) root_x: f32,
    pub(crate) root_y: f32,
    /// Flyout top relative to the root's top (None when no flyout is open).
    pub(crate) fly_off: Option<f32>,
    /// Flyout goes on the left (no room on the right).
    pub(crate) flip: bool,
}

/// Lay the menu out ourselves (every row height is fixed). The root and the
/// flyout used to share one window-snapped box: near the bottom, opening a
/// tall flyout pushed the whole menu up, the pointer left the parent row,
/// the flyout closed, the menu dropped back… and looped (issue #15).
pub(crate) fn menu_layout(win: (f32, f32), at: (f32, f32), nodes: &[MenuNode], open_sub: Option<usize>) -> MenuLayout {
    const MARGIN: f32 = 8.0;
    const PAD: f32 = 10.0; // py_1 + border
    const EST_W: f32 = 230.0; // panel width estimate (min 210 + labels)
    let (win_w, win_h) = win;
    let panel_h = |nodes: &[MenuNode]| nodes.iter().map(MenuNode::height).sum::<f32>() + PAD;
    let root_y = at.1.min(win_h - panel_h(nodes) - MARGIN).max(MARGIN);
    let root_x = at.0.min(win_w - EST_W - MARGIN).max(MARGIN);
    // Flyout: top aligned to its parent row, slid up just enough to fit.
    let fly_off = open_sub.and_then(|si| match nodes.get(si) {
        Some(MenuNode::Sub { items, .. }) => {
            let off: f32 = nodes[..si].iter().map(MenuNode::height).sum();
            Some(off.min(win_h - MARGIN - panel_h(items) - root_y).max(MARGIN - root_y))
        }
        _ => None,
    });
    MenuLayout { root_x, root_y, fly_off, flip: root_x + 2.0 * EST_W + MARGIN > win_w }
}

/// Context-menu row height (fixed so flyout alignment is deterministic).
pub(crate) const MENU_ROW_H: f32 = 26.0;

pub(crate) fn mi(
    label: impl Into<String>,
    on: impl Fn(&mut Folio, &mut Window, &mut Context<Folio>) + 'static,
) -> MenuNode {
    MenuNode::Item {
        label: label.into(),
        hint: None,
        icon_app: None,
        dot: None,
        checked: false,
        danger: false,
        on: Rc::new(on),
    }
}

pub(crate) fn mi_app_icon(
    label: impl Into<String>,
    app: PathBuf,
    on: impl Fn(&mut Folio, &mut Window, &mut Context<Folio>) + 'static,
) -> MenuNode {
    let mut node = mi(label, on);
    if let MenuNode::Item { icon_app, .. } = &mut node {
        *icon_app = Some(app);
    }
    node
}

/// The fixed-key hint for Rename in menus: ↩, unless Return is set to open
/// items (then Rename is only its rebindable shortcut, shown elsewhere).
pub(crate) fn rename_hint() -> &'static str {
    if prefs().enter_opens { "" } else { "↩" }
}

pub(crate) fn mi_hint(
    label: impl Into<String>,
    hint: &'static str,
    on: impl Fn(&mut Folio, &mut Window, &mut Context<Folio>) + 'static,
) -> MenuNode {
    match mi(label, on) {
        MenuNode::Item { label, icon_app, dot, checked, danger, on, .. } => {
            MenuNode::Item { label, hint: Some(hint), icon_app, dot, checked, danger, on }
        }
        other => other,
    }
}

pub(crate) fn mi_danger(
    label: impl Into<String>,
    hint: Option<&'static str>,
    on: impl Fn(&mut Folio, &mut Window, &mut Context<Folio>) + 'static,
) -> MenuNode {
    match mi(label, on) {
        MenuNode::Item { label, icon_app, dot, checked, on, .. } => {
            MenuNode::Item { label, hint, icon_app, dot, checked, danger: true, on }
        }
        other => other,
    }
}

pub(crate) fn mi_dot(
    label: impl Into<String>,
    dot: u32,
    on: impl Fn(&mut Folio, &mut Window, &mut Context<Folio>) + 'static,
) -> MenuNode {
    match mi(label, on) {
        MenuNode::Item { label, hint, icon_app, checked, danger, on, .. } => {
            MenuNode::Item { label, hint, icon_app, dot: Some(dot), checked, danger, on }
        }
        other => other,
    }
}

pub(crate) fn mi_check(
    label: impl Into<String>,
    checked: bool,
    on: impl Fn(&mut Folio, &mut Window, &mut Context<Folio>) + 'static,
) -> MenuNode {
    match mi(label, on) {
        MenuNode::Item { label, hint, icon_app, dot, danger, on, .. } => {
            MenuNode::Item { label, hint, icon_app, dot, checked, danger, on }
        }
        other => other,
    }
}

pub(crate) struct ContextMenu {
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) target: Option<(PathBuf, bool)>,
    /// The menu tree, built once at open.
    pub(crate) nodes: Vec<MenuNode>,
    /// Index of the root `Sub` whose flyout panel is open.
    pub(crate) open_sub: Option<usize>,
    pub(crate) flyout_scroll: ScrollHandle,
    /// Highlighted root row (mouse hover or keyboard).
    pub(crate) sel_root: Option<usize>,
    /// Highlighted row inside the open flyout (`None` = focus in the root).
    pub(crate) sel_sub: Option<usize>,
}

/// In-progress inline rename of a file/folder.
pub(crate) struct Rename {
    pub(crate) pane: usize,
    pub(crate) path: PathBuf,
    pub(crate) text: String,
    /// Text cursor (char index) within `text`.
    pub(crate) cursor: usize,
    /// Selection anchor (char index); `Some` and different from `cursor` means
    /// that range is selected (initially the file stem or full folder name).
    pub(crate) anchor: Option<usize>,
}

/// A user-defined sidebar group: a named collection of files/folders.
#[derive(Clone)]
pub(crate) struct Group {
    pub(crate) name: String,
    pub(crate) paths: Vec<PathBuf>,
}

/// What a right-click in the sidebar targeted (drives its context menu).
#[derive(Clone)]
pub(crate) enum SidebarTarget {
    /// Empty sidebar space → offer "New Group".
    Empty,
    /// A pinned bookmark path → offer "Remove Bookmark".
    Bookmark(PathBuf),
    /// A group's header (by index) → offer "Delete Group".
    GroupHeader(usize),
    /// A member of a group: (group index, path) → offer "Remove from Group".
    GroupMember(usize, PathBuf),
    /// A saved SFTP server → offer "Edit…" / "Remove".
    Sftp(SftpServer),
    /// A tab chip: (pane, tab index) → New Tab / Duplicate / Close / Close Others.
    Tab(usize, usize),
    /// The nav/path bar of a pane → New Tab / Copy Path / Open in Terminal.
    NavBar(usize),
    /// A mounted volume (USB drive, disk image, network share) → Open / Eject.
    Volume(PathBuf),
}

/// One row in the command palette: a title, a gray subtitle (full path), and
/// what happens on activation.
pub(crate) struct PaletteItem {
    pub(crate) title: String,
    pub(crate) subtitle: String,
    pub(crate) action: Action,
    pub(crate) is_dir: bool,
    /// Matched characters to highlight, as byte ranges into `title` /
    /// `subtitle` (empty when the row didn't come from the fuzzy index).
    pub(crate) title_hl: Vec<std::ops::Range<usize>>,
    pub(crate) subtitle_hl: Vec<std::ops::Range<usize>>,
}

/// One row in the main listing, with the metadata we display.
#[derive(Clone)]
pub(crate) struct Entry {
    pub(crate) name: String,
    pub(crate) is_dir: bool,
    pub(crate) size: u64,
    pub(crate) modified: Option<SystemTime>,
    pub(crate) created: Option<SystemTime>,
    /// Whether size/dates have been read (the fast first pass leaves them empty).
    pub(crate) loaded: bool,
    /// Filesystem location when this row is displayed outside its physical parent.
    pub(crate) target: Option<PathBuf>,
}

impl Entry {
    pub(crate) fn unloaded(name: String, is_dir: bool) -> Self {
        Self { name, is_dir, size: 0, modified: None, created: None, loaded: false, target: None }
    }

    pub(crate) fn path(&self, dir: &Path) -> PathBuf {
        self.target.clone().unwrap_or_else(|| dir.join(&self.name))
    }
}

/// A file's cloud-storage materialization state. Detected from the kernel's
/// `SF_DATALESS` flag, which Finder itself uses — set on iCloud and File
/// Provider (Dropbox, Google Drive, OneDrive, …) placeholders whose bytes live
/// in the cloud, not on disk.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CloudSync {
    /// Not a cloud placeholder: an ordinary local file, or a fully downloaded
    /// cloud file. No badge.
    Local,
    /// Online-only: content is in the cloud, not materialized on disk.
    OnlineOnly,
    /// Actively downloading (we kicked off a materialize; clears once local).
    Syncing,
}

/// `SF_DATALESS` (super-user file flag): the bytes aren't on disk — a cloud
/// placeholder. See `chflags(2)` / `<sys/stat.h>`.
pub(crate) const SF_DATALESS: u32 = 0x4000_0000;

/// How the listing is sorted. `None` uses ascending natural name order.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum SortKey {
    None,
    Name,
    Kind,
    Modified,
    Created,
    Size,
}

impl SortKey {
    pub(crate) const ALL: &[Self] = &[Self::None, Self::Name, Self::Kind, Self::Modified, Self::Created, Self::Size];

    pub(crate) fn label(self) -> &'static str {
        match self {
            SortKey::None => i18n::s().none,
            SortKey::Name => i18n::s().name,
            SortKey::Kind => i18n::s().kind,
            SortKey::Modified => i18n::s().date_modified,
            SortKey::Created => i18n::s().date_created,
            SortKey::Size => i18n::s().size,
        }
    }
}


/// One display row of a grouped List view.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum RowRef {
    /// Section header number `k` (index into `Tab::group_marks`).
    Header(usize),
    /// Blank row separating two sections (rows are all one height, so extra
    /// spacing is a whole empty row).
    Spacer,
    /// A file/folder row: index into `Tab::entries`.
    Entry(usize),
}

impl Tab {
    pub(crate) fn is_finder_recents(&self) -> bool {
        self.remote.is_none() && crate::macos::is_finder_recents(&self.current_dir)
    }

    pub(crate) fn parent_dir(&self) -> Option<PathBuf> {
        if self.is_finder_recents() { return None; }
        if self.remote.is_none() && crate::macos::icloud_container_for_docs(&self.current_dir).is_some() {
            return Some(crate::macos::icloud_drive_root());
        }
        self.current_dir.parent().map(Path::to_path_buf)
    }

    /// Sort `entries` by this tab's criterion, then (if grouping is on) stable-
    /// group them by kind and rebuild the section boundaries.
    pub(crate) fn resort(&mut self) {
        let (key, asc) = (self.sort_key, self.sort_asc);
        let p = prefs();
        let recents = self.is_finder_recents();
        if recents && key == SortKey::None {
            // Restore Spotlight order after changing the sort or turning off grouping.
            if let Some(order) = &self.recents_order {
                self.entries.sort_by_key(|e| e.target.as_ref().and_then(|path| order.get(path)).copied());
            }
        }
        if recents && (key != SortKey::None || p.group_by_kind) && self.recents_order.is_none() {
            self.recents_order = Some(self.entries.iter().enumerate()
                .filter_map(|(i, e)| Some((e.target.clone()?, i))).collect());
        }
        if !recents || key != SortKey::None {
            sort_entries(&mut self.entries, key, asc, p.folders_first);
        }
        if p.group_by_kind {
            let reverse = key == SortKey::Kind && !asc;
            self.group_marks = group_entries_by_kind(&mut self.entries, reverse, p.folders_first);
        } else {
            self.group_marks.clear();
        }
    }

    /// Whether the List view currently shows section headers.
    pub(crate) fn grouped(&self) -> bool {
        prefs().group_by_kind
            && self.view == ViewMode::List
            && self.find_query.is_none()
            && self.group_marks.last().is_some_and(|m| m.0 + m.2 == self.entries.len())
    }

    /// Layout: group `k` is [spacer (k>0)] [header] [entries...], so its header
    /// sits at row `start_k + 2k` and its entries follow at `ix + 2k + 1`.
    pub(crate) fn rows_len(&self) -> usize {
        if self.grouped() {
            self.entries.len() + 2 * self.group_marks.len() - 1
        } else {
            self.entries.len()
        }
    }

    /// Display row (excluding ".." row) of entry index `ix`.
    pub(crate) fn entry_row(&self, ix: usize) -> usize {
        if !self.grouped() {
            return ix;
        }
        let k = self.group_marks.iter().take_while(|m| m.0 <= ix).count().saturating_sub(1);
        ix + 2 * k + 1
    }

    /// What lives at display `row` (excluding ".." row), or `None` past the end.
    pub(crate) fn row_ref(&self, row: usize) -> Option<RowRef> {
        if !self.grouped() {
            return (row < self.entries.len()).then_some(RowRef::Entry(row));
        }
        for (k, m) in self.group_marks.iter().enumerate() {
            let header = m.0 + 2 * k;
            let block_start = header - usize::from(k > 0);
            if row < block_start {
                return Some(RowRef::Entry(row - (2 * k - 1)));
            }
            if k > 0 && row == header - 1 {
                return Some(RowRef::Spacer);
            }
            if row == header {
                return Some(RowRef::Header(k));
            }
        }
        let g = self.group_marks.len();
        let ix = row.checked_sub(2 * g - 1)?;
        (ix < self.entries.len()).then_some(RowRef::Entry(ix))
    }
}

/// Broad category for "Group by Kind": (display rank, name). Related formats
/// share a section (all images, the Office suite…); PDF stays its own.
fn kind_category(name: &str, is_dir: bool) -> (u8, &'static str) {
    if is_dir {
        return (0, "Folders");
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase());
    match ext.as_deref() {
        Some("jpg" | "jpeg" | "png" | "gif" | "bmp" | "tiff" | "tif" | "heic" | "heif" | "webp" | "svg" | "ico") => {
            (1, "Images")
        }
        Some("mp4" | "mov" | "avi" | "mkv" | "webm" | "m4v" | "wmv" | "flv") => (2, "Videos"),
        Some("mp3" | "wav" | "flac" | "aac" | "m4a" | "ogg" | "aiff" | "wma" | "opus") => (3, "Audio"),
        Some(
            "doc" | "docx" | "xls" | "xlsx" | "xlsm" | "xlsb" | "ppt" | "pptx" | "odt" | "ods" | "odp"
            | "pages" | "numbers" | "key",
        ) => (4, "Office"),
        Some("pdf") => (5, "PDF"),
        Some(
            "txt" | "md" | "rtf" | "log" | "csv" | "tsv" | "rs" | "py" | "js" | "ts" | "tsx" | "jsx" | "c"
            | "cpp" | "h" | "hpp" | "go" | "java" | "rb" | "swift" | "zig" | "sh" | "json" | "toml" | "yaml"
            | "yml" | "html" | "css",
        ) => (6, "Text & Code"),
        Some("zip" | "tar" | "gz" | "7z" | "rar" | "bz2" | "xz") => (7, "Archives"),
        Some("app" | "dmg" | "pkg") => (8, "Apps & Installers"),
        _ => (9, "Other"),
    }
}

/// Stable-group `entries` by broad category (already sorted by the user's
/// criterion) and return the section boundaries. Sections follow a fixed order
/// (reversed when sorting by Kind descending, with optional folder priority).
/// Order inside a section is kept.
pub(crate) fn group_entries_by_kind(
    entries: &mut [Entry],
    reverse: bool,
    folders_first: bool,
) -> Vec<(usize, String, usize)> {
    use std::cmp::Reverse;
    if reverse {
        entries.sort_by_cached_key(|e| {
            (folders_first && !e.is_dir, Reverse(kind_category(&e.name, e.is_dir).0))
        });
    } else {
        entries.sort_by_cached_key(|e| kind_category(&e.name, e.is_dir).0);
    }
    let mut marks: Vec<(usize, String, usize)> = Vec::new();
    let mut last_rank = None;
    for (i, e) in entries.iter().enumerate() {
        let (rank, label) = kind_category(&e.name, e.is_dir);
        if last_rank == Some(rank) {
            if let Some(m) = marks.last_mut() {
                m.2 += 1;
            }
        } else {
            marks.push((i, label.to_string(), 1));
            last_rank = Some(rank);
        }
    }
    marks
}

/// How items are displayed in a pane.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ViewMode {
    List,
    Icons,
    Columns,
    Gallery,
}

/// One open tab: an independent directory view with its own history, scroll,
/// find, and path-edit state.
pub(crate) struct Tab {
    pub(crate) current_dir: PathBuf,
    pub(crate) entries: Vec<Entry>,
    /// Original positions in the current Spotlight listing before sorting or grouping.
    pub(crate) recents_order: Option<HashMap<PathBuf, usize>>,
    /// Back/forward navigation history and our position within it.
    pub(crate) history: Vec<PathBuf>,
    pub(crate) hist_pos: usize,
    /// Deepest directory visited along the current lineage. When we move up to
    /// an ancestor, the breadcrumb keeps showing this path's trailing segments
    /// (grayed out) so the user can click forward into them again.
    pub(crate) deepest: Option<PathBuf>,
    /// When `Some`, the path bar is an editable text field holding this string.
    pub(crate) editing_path: Option<String>,
    /// Text-cursor position (char index) within `editing_path`.
    pub(crate) path_cursor: usize,
    /// Selection anchor (char index) within `editing_path`; `Some` and different
    /// from `path_cursor` means a range is selected (Option+Shift+Arrow, Cmd+A).
    pub(crate) path_anchor: Option<usize>,
    /// When `Some`, an in-directory "find" filter is active (opened by `/`).
    /// `find_results` holds the matching `entries` indices, best match first.
    pub(crate) find_query: Option<String>,
    pub(crate) find_results: Vec<usize>,
    /// Text cursor (char index) within `find_query`.
    pub(crate) find_cursor: usize,
    /// Selection anchor (char index) within `find_query`; `Some` and different
    /// from `find_cursor` means a range is selected (Option+Shift+Arrow, Cmd+A).
    pub(crate) find_anchor: Option<usize>,
    /// Result set of the active `content:` Spotlight search (absolute paths in
    /// this folder), and the term it corresponds to. `None` = no content
    /// search resolved yet.
    pub(crate) content_hits: Option<HashSet<PathBuf>>,
    pub(crate) content_for: Option<String>,
    /// Bumps each time a content search is kicked off, so a stale mdfind result
    /// is discarded.
    pub(crate) content_gen: u64,
    pub(crate) scroll_handle: UniformListScrollHandle,
    /// Horizontal scroll of the columns (when they're wider than the pane).
    pub(crate) h_scroll: ScrollHandle,
    /// The path bar's horizontal scroll, and the (shown path, current dir)
    /// it was last pinned for — it re-pins to the current folder's crumb
    /// whenever that changes, so a long path shows where you are.
    pub(crate) crumb_scroll: ScrollHandle,
    pub(crate) crumb_pinned: RefCell<Option<(PathBuf, PathBuf)>>,
    /// The path editor's horizontal scroll (keeps the caret in view).
    pub(crate) path_scroll: ScrollHandle,
    /// This tab shows Settings instead of a folder (the "Settings in a tab"
    /// preference). `current_dir` is just a placeholder then.
    pub(crate) settings: bool,
    /// The set of selected items.
    pub(crate) selection: HashSet<PathBuf>,
    /// The focused item (last clicked): used for shift-range and the inspector.
    pub(crate) anchor: Option<PathBuf>,
    /// Sort criterion and direction for this tab's listing.
    pub(crate) sort_key: SortKey,
    pub(crate) sort_asc: bool,
    /// Section boundaries over `entries` (first entry index, kind label,
    /// count), rebuilt by `sort_tab`. Empty unless grouping is on.
    pub(crate) group_marks: Vec<(usize, String, usize)>,
    /// How items are displayed.
    pub(crate) view: ViewMode,
    /// Column view: the chain of folders selected, one per cascading column.
    pub(crate) col_chain: Vec<PathBuf>,
    /// Column view: which column currently has keyboard focus.
    pub(crate) col_active: usize,
    /// Generation of the latest load, so a stale background metadata fill is
    /// discarded if the user navigated away.
    pub(crate) load_gen: u64,
    /// The folder `entries` currently lists (`None` until a listing lands).
    /// Re-listing that same folder keeps the old rows up until the new ones
    /// arrive; a different folder starts from an empty list.
    pub(crate) listed: Option<PathBuf>,
    /// A load is in flight (from `reload_pane` until its stat pass lands).
    pub(crate) loading: bool,
    /// The watcher saw more changes while `loading`: reload once it finishes
    /// (rather than restarting, which a constantly-written folder would starve).
    pub(crate) reload_queued: bool,
    /// An item to scroll into view once the listing that contains it arrives
    /// (revealing a just-created file before its folder has re-listed).
    pub(crate) pending_reveal: Option<PathBuf>,
    /// A newly created dotfile to keep visible while it is focused.
    pub(crate) revealed_hidden: Option<PathBuf>,
    /// Successful paste destinations to select when the folder reloads.
    pub(crate) pending_select: Option<Vec<PathBuf>>,
    /// Last time this tab's list scrolled; drives the scrollbar's fade-out.
    pub(crate) last_scroll: Instant,
    /// Bumped per scroll so the fade-out animation restarts from opaque.
    pub(crate) scroll_epoch: u64,
    /// The directory's signature as of the last load; the watcher reloads the
    /// tab when the folder changes underneath us (new download, deletion, …).
    pub(crate) dir_sig: Option<DirSig>,
    /// Same, for the deeper Column-view folders (`col_chain`), so a column
    /// showing e.g. Downloads picks up new files too.
    pub(crate) col_sigs: HashMap<PathBuf, DirSig>,
    /// When `Some`, this tab browses a remote SFTP server; `current_dir` is a
    /// remote absolute path on that host. `None` = a normal local tab.
    pub(crate) remote: Option<SftpServer>,
}

impl Tab {
    pub(crate) fn new(dir: PathBuf) -> Self {
        // Starts empty: the listing is read off the UI thread by `reload_pane`.
        Tab {
            current_dir: dir.clone(),
            entries: Vec::new(),
            recents_order: None,
            history: vec![dir.clone()],
            hist_pos: 0,
            deepest: Some(dir),
            editing_path: None,
            path_cursor: 0,
            path_anchor: None,
            find_query: None,
            find_results: Vec::new(),
            find_cursor: 0,
            find_anchor: None,
            content_hits: None,
            content_for: None,
            content_gen: 0,
            scroll_handle: UniformListScrollHandle::new(),
            h_scroll: ScrollHandle::new(),
            crumb_scroll: ScrollHandle::new(),
            crumb_pinned: RefCell::new(None),
            path_scroll: ScrollHandle::new(),
            settings: false,
            selection: HashSet::new(),
            anchor: None,
            sort_key: SortKey::None,
            sort_asc: true,
            group_marks: Vec::new(),
            view: ViewMode::List,
            col_chain: Vec::new(),
            col_active: 0,
            load_gen: 0,
            listed: None,
            loading: false,
            reload_queued: false,
            pending_reveal: None,
            revealed_hidden: None,
            pending_select: None,
            last_scroll: Instant::now(),
            scroll_epoch: 0,
            dir_sig: None,
            col_sigs: HashMap::new(),
            remote: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ClipboardMode {
    Copy,
    Cut,
}

#[derive(Clone, Debug)]
pub(crate) struct FileClipboard {
    pub(crate) mode: ClipboardMode,
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) path_set: HashSet<PathBuf>,
    pub(crate) change_count: isize,
}

impl FileClipboard {
    pub(crate) fn new(mode: ClipboardMode, paths: Vec<PathBuf>, change_count: isize) -> Self {
        let path_set = paths.iter().cloned().collect();
        Self { mode, paths, path_set, change_count }
    }

    pub(crate) fn is_cut_path(&self, path: &Path) -> bool {
        self.mode == ClipboardMode::Cut && self.path_set.contains(path)
    }

    pub(crate) fn is_current_cut(&self, change_count: isize) -> bool {
        self.mode == ClipboardMode::Cut && self.change_count == change_count
    }

    pub(crate) fn clear_cut(clipboard: &mut Option<Self>) -> bool {
        if clipboard.as_ref().is_some_and(|clip| clip.mode == ClipboardMode::Cut) {
            *clipboard = None;
            return true;
        }
        false
    }
}

pub(crate) struct ConflictEntry {
    pub(crate) src: PathBuf,
    pub(crate) dest: PathBuf,
    pub(crate) src_is_dir: bool,
    pub(crate) src_size: Option<u64>,
    pub(crate) src_modified: Option<SystemTime>,
    pub(crate) dest_is_dir: bool,
    pub(crate) dest_size: Option<u64>,
    pub(crate) dest_modified: Option<SystemTime>,
}

pub(crate) struct ConfirmDropMove {
    pub(crate) pane: usize,
    pub(crate) dest_dir: PathBuf,
    pub(crate) srcs: Vec<PathBuf>,
}

pub(crate) struct ConflictDialog {
    pub(crate) pane: usize,
    pub(crate) dest_dir: PathBuf,
    pub(crate) kind: TransferKind,
    pub(crate) clear_cut_on_start: bool,
    pub(crate) ready: Vec<TransferItem>,
    pub(crate) conflicts: Vec<ConflictEntry>,
    pub(crate) index: usize,
    pub(crate) apply_all: bool,
}

/// A pane: a column in the canvas holding a stack of tabs.
pub(crate) struct Pane {
    pub(crate) tabs: Vec<Tab>,
    pub(crate) active: usize,
    /// This pane's List-view column preferences. Per pane, so resizing a
    /// column in one half of a split leaves the other half alone.
    pub(crate) widths: ColumnWidths,
}

impl Pane {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Pane {
            tabs: vec![Tab::new(dir)],
            widths: ColumnWidths::default(),
            active: 0,
        }
    }

    pub(crate) fn remove_tab(&mut self, index: usize) -> Option<Tab> {
        if index >= self.tabs.len() {
            return None;
        }
        let removed = self.tabs.remove(index);
        if index < self.active {
            self.active -= 1;
        }
        self.active = self.active.min(self.tabs.len().saturating_sub(1));
        Some(removed)
    }

    /// Keep one pane for the tab strip even when the workspace becomes empty.
    pub(crate) fn close_tab(panes: &mut Vec<Self>, pane: usize, tab: usize) -> Option<Tab> {
        let removed = panes.get_mut(pane)?.remove_tab(tab)?;
        if panes.len() > 1 && panes[pane].tabs.is_empty() {
            panes.remove(pane);
        }
        Some(removed)
    }

    pub(crate) fn insert_folders(&mut self, index: usize, dirs: Vec<PathBuf>) {
        if dirs.is_empty() {
            return;
        }
        let start = index.min(self.tabs.len());
        self.active = start + dirs.len() - 1;
        self.tabs.splice(start..start, dirs.into_iter().map(Tab::new));
    }

    /// An empty workspace receives the folders directly. Otherwise the right
    /// pane receives them, creating it only for the first split.
    pub(crate) fn split_folders(panes: &mut Vec<Self>, dirs: Vec<PathBuf>) -> Option<usize> {
        if dirs.is_empty() {
            return None;
        }
        if panes.len() == 1 && !panes[0].tabs.is_empty() {
            panes.push(Self { tabs: Vec::new(), active: 0, widths: panes[0].widths });
        }
        let (index, right) = panes.iter_mut().enumerate().next_back()?;
        right.insert_folders(right.tabs.len(), dirs);
        Some(index)
    }

    pub(crate) fn active_tab(&self) -> &Tab {
        &self.tabs[self.active]
    }

    pub(crate) fn active_tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }
}

/// The text field typing goes to — same precedence as `on_key`.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum TextField {
    Group,
    NewFile,
    Help,
    Batch,
    Rename,
    Path(usize),
    Find(usize),
    Term,
    Palette,
}

/// Payload for reordering a bookmark by drag: its index.
#[derive(Clone, Copy)]
pub(crate) struct BookmarkDrag(pub(crate) usize);

#[derive(Clone)]
pub(crate) struct FolderDrag {
    pub(crate) path: PathBuf,
    pub(crate) bookmark_index: Option<usize>,
}

/// Payload for a tab drag: which pane/tab is being dragged.
#[derive(Clone, Copy)]
pub(crate) struct TabDrag {
    pub(crate) pane: usize,
    pub(crate) tab: usize,
}

/// A small floating tooltip (used by the collapsed sidebar to show a row's
/// name/path on hover).
pub(crate) struct TooltipView {
    pub(crate) text: String,
}

impl Render for TooltipView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme();
        div()
            .px_2()
            .py_1()
            .rounded_md()
            .bg(Theme::alpha(t.surface, 0xf2))
            .border_1()
            .border_color(rgb(t.border))
            .text_color(rgb(t.text))
            .text_xs()
            .shadow_lg()
            .child(self.text.clone())
    }
}

/// The floating preview rendered under the cursor while dragging a tab.
pub(crate) struct TabDragPreview {
    pub(crate) label: String,
}

impl Render for TabDragPreview {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme();
        div()
            .px_3()
            .py_1()
            .rounded_md()
            .bg(Theme::alpha(t.surface, 0xf2))
            .border_1()
            .border_color(rgb(t.accent))
            .text_color(rgb(t.text))
            .text_sm()
            .shadow_lg()
            .child(self.label.clone())
    }
}

/// Which cloud store a path belongs to, for routing download/evict.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloudKind {
    /// iCloud Drive — full download + evict via Foundation.
    ICloud,
    /// A third-party File Provider store (Dropbox, Google Drive, OneDrive, …) —
    /// download works when the provider is running; evict is provider-driven.
    Provider,
}

/// A path shown with the home directory abbreviated to `~`.
pub(crate) fn display_path(p: &Path) -> String {
    let home = home_dir();
    if let Ok(rest) = p.strip_prefix(&home) {
        if rest.as_os_str().is_empty() {
            return "~".to_string();
        }
        return format!("~/{}", rest.display());
    }
    p.display().to_string()
}

/// Expand a leading `~` to the home directory.
pub(crate) fn expand_path(s: &str) -> PathBuf {
    if s == "~" {
        home_dir()
    } else if let Some(rest) = s.strip_prefix("~/") {
        home_dir().join(rest)
    } else {
        PathBuf::from(s)
    }
}

/// Resolve a `cd` argument against `cwd` (handles `~`, absolute, relative, `..`).
pub(crate) fn resolve_dir(cwd: &Path, arg: &str) -> PathBuf {
    let arg = arg.trim();
    if arg.is_empty() || arg == "~" {
        return if arg == "~" { home_dir() } else { cwd.to_path_buf() };
    }
    if let Some(rest) = arg.strip_prefix("~/") {
        return normalize_path(&home_dir().join(rest));
    }
    let p = PathBuf::from(arg);
    let joined = if p.is_absolute() { p } else { cwd.join(p) };
    normalize_path(&joined)
}

/// Lexically normalize a path, collapsing `.` and `..` without touching disk.
fn normalize_path(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Longest common string prefix across the given strings.
pub(crate) fn longest_common_prefix<'a>(it: impl Iterator<Item = &'a str>) -> String {
    let mut prefix: Option<String> = None;
    for s in it {
        match prefix {
            None => prefix = Some(s.to_string()),
            Some(ref mut p) => {
                let common: String = p
                    .chars()
                    .zip(s.chars())
                    .take_while(|(a, b)| a == b)
                    .map(|(a, _)| a)
                    .collect();
                *p = common;
            }
        }
    }
    prefix.unwrap_or_default()
}

/// One clickable row in the right-click context menu.
/// Append a separator, unless the menu is empty or one is already last
/// (sections are conditional, so back-to-back separators would show up).
pub(crate) fn push_menu_sep(nodes: &mut Vec<MenuNode>) {
    if !matches!(nodes.last(), None | Some(MenuNode::Sep)) {
        nodes.push(MenuNode::Sep);
    }
}

/// Move a menu highlight by `delta`, wrapping and skipping rows that can't be
/// selected (separators, disabled). `None` starts from the appropriate end.
pub(crate) fn step_menu_sel(nodes: &[MenuNode], cur: Option<usize>, delta: isize) -> Option<usize> {
    let n = nodes.len() as isize;
    if n == 0 {
        return None;
    }
    let mut i = match cur {
        Some(c) => c as isize,
        None => {
            if delta > 0 {
                -1
            } else {
                n
            }
        }
    };
    for _ in 0..n {
        i += delta;
        if i < 0 {
            i = n - 1;
        } else if i >= n {
            i = 0;
        }
        if nodes[i as usize].selectable() {
            return Some(i as usize);
        }
    }
    cur
}

/// Move a path to the macOS Trash (recoverable). Returns whether it succeeded.
// ----- Get Info / batch rename models ---------------------------------------

/// The open Get Info card.
pub(crate) struct InfoPanel {
    pub(crate) path: PathBuf,
    pub(crate) is_dir: bool,
    pub(crate) info: FileInfo,
    /// "rwxr-xr-x"-style, with the octal mode.
    pub(crate) perms: String,
    /// "user (group)", filled in off-thread.
    pub(crate) owner: String,
    /// (bytes, items); `None` while a folder is still being summed.
    pub(crate) total: Option<(u64, u64)>,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum BatchMode {
    /// Find → replace within each name (extension untouched).
    Replace,
    /// Insert text before or after each name (before the extension).
    Add,
    /// "Name 1", "Name 2", … keeping each extension.
    Number,
}

impl BatchMode {
    pub(crate) fn label(self) -> &'static str {
        let strings = i18n::s();
        match self {
            Self::Replace => strings.replace_text,
            Self::Add => strings.add_text,
            Self::Number => strings.number,
        }
    }

    pub(crate) fn field_count(self) -> usize {
        match self {
            BatchMode::Add => 1,
            _ => 2,
        }
    }
}

/// The open "Rename N Items" dialog.
pub(crate) struct BatchRename {
    pub(crate) pane: usize,
    pub(crate) targets: Vec<PathBuf>,
    pub(crate) mode: BatchMode,
    /// Find / Text / Name, depending on the mode.
    pub(crate) a: String,
    /// Replace with / Start at.
    pub(crate) b: String,
    /// Which text field has focus (0 = `a`, 1 = `b`).
    pub(crate) field: usize,
    /// Add mode: insert after the name (else before).
    pub(crate) after: bool,
}

impl BatchRename {
    pub(crate) fn field_mut(&mut self) -> &mut String {
        if self.field == 0 { &mut self.a } else { &mut self.b }
    }

    /// The rename each target would get: (from, to, problem). A problem
    /// (bad character, empty, or two items ending up with the same name /
    /// clobbering an item not being renamed) blocks applying.
    pub(crate) fn plan(&self) -> Vec<(PathBuf, PathBuf, Option<&'static str>)> {
        let start: u64 = self.b.trim().parse().unwrap_or(1);
        let mut out: Vec<(PathBuf, PathBuf, Option<&'static str>)> = self
            .targets
            .iter()
            .enumerate()
            .map(|(i, from)| {
                let name = from.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                // Folders and dotfiles have no extension to protect.
                let (stem, ext) = match name.rfind('.') {
                    Some(dot) if dot > 0 && !from.is_dir() => (name[..dot].to_string(), name[dot..].to_string()),
                    _ => (name.clone(), String::new()),
                };
                let new = match self.mode {
                    BatchMode::Replace if self.a.is_empty() => name.clone(),
                    BatchMode::Replace => format!("{}{ext}", stem.replace(&self.a, &self.b)),
                    BatchMode::Add if self.after => format!("{stem}{}{ext}", self.a),
                    BatchMode::Add => format!("{}{stem}{ext}", self.a),
                    BatchMode::Number if self.a.trim().is_empty() => name.clone(),
                    BatchMode::Number => format!("{} {}{ext}", self.a.trim(), start + i as u64),
                };
                let problem = if new.trim().is_empty() {
                    Some(i18n::s().empty_name)
                } else if new.contains('/') || new.contains(':') {
                    Some(i18n::s().invalid_name_characters)
                } else {
                    None
                };
                (from.clone(), from.with_file_name(new), problem)
            })
            .collect();
        // Collisions: within the batch, or with an existing item that isn't
        // itself being renamed away.
        let mut seen: HashMap<String, usize> = HashMap::new();
        for (from, to, _) in &out {
            if from != to {
                *seen.entry(to.to_string_lossy().to_lowercase()).or_default() += 1;
            }
        }
        let renamed_away: HashSet<String> = out
            .iter()
            .filter(|(f, t, _)| f != t)
            .map(|(f, _, _)| f.to_string_lossy().to_lowercase())
            .collect();
        for (from, to, problem) in out.iter_mut() {
            if problem.is_some() || from == to {
                continue;
            }
            let key = to.to_string_lossy().to_lowercase();
            let case_only = key == from.to_string_lossy().to_lowercase();
            if seen.get(&key).copied().unwrap_or(0) > 1
                || (!case_only && to.exists() && !renamed_away.contains(&key))
            {
                *problem = Some(i18n::s().name_taken);
            }
        }
        out
    }
}

/// `ls -l`-style permission string plus octal, e.g. "rwxr-xr-x (755)".
pub(crate) fn mode_string(mode: u32, is_dir: bool) -> String {
    let bits = ['r', 'w', 'x'];
    let mut s = String::from(if is_dir { "d" } else { "-" });
    for i in (0..9).rev() {
        s.push(if mode & (1 << i) != 0 { bits[(8 - i) % 3] } else { '-' });
    }
    format!("{s} ({:o})", mode & 0o777)
}

/// 1234567 → "1,234,567".
pub(crate) fn group_digits(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// "1 item" / "3 items".
pub(crate) fn items_label(n: usize) -> String {
    i18n::fmt_items(n)
}

/// A stable English kind label for sorting.
pub(crate) fn kind_label(name: &str, is_dir: bool) -> String {
    kind_label_for(i18n::Locale::En, name, is_dir)
}

pub(crate) fn kind_display_label(name: &str, is_dir: bool) -> String {
    kind_label_for(i18n::locale(), name, is_dir)
}

fn kind_label_for(locale: i18n::Locale, name: &str, is_dir: bool) -> String {
    let strings = i18n::strings_for(locale);
    if is_dir {
        return strings.directory.to_owned();
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase());

    match ext.as_deref() {
        Some("xlsx" | "xls" | "xlsm" | "xlsb") => strings.microsoft_excel.to_owned(),
        Some("docx" | "doc") => strings.microsoft_word.to_owned(),
        Some("pptx" | "ppt") => strings.microsoft_powerpoint.to_owned(),
        Some("pdf") => strings.pdf_document.to_owned(),
        Some("txt" | "md" | "rtf" | "log") => strings.text_document.to_owned(),
        Some("csv" | "tsv") => strings.csv_file.to_owned(),
        Some("dwg") => strings.dwg_file.to_owned(),
        Some("dxf") => strings.dxf_file.to_owned(),
        // Images/video/audio/archives show their format, e.g. "PNG Image".
        Some("jpg" | "jpeg") => strings.jpeg_image.to_owned(),
        Some(e @ ("png" | "gif" | "bmp" | "tiff" | "heic" | "webp" | "svg")) => {
            format!("{} {}", e.to_uppercase(), strings.kind_image)
        }
        Some(e @ ("mp4" | "mov" | "avi" | "mkv" | "webm" | "m4v")) => {
            format!("{} {}", e.to_uppercase(), strings.kind_video)
        }
        Some(e @ ("mp3" | "wav" | "flac" | "aac" | "m4a" | "ogg")) => {
            format!("{} {}", e.to_uppercase(), strings.kind_audio)
        }
        Some(e @ ("zip" | "tar" | "gz" | "7z" | "rar" | "bz2" | "xz" | "dmg")) => {
            format!("{} {}", e.to_uppercase(), strings.kind_archive)
        }
        Some(
            "rs" | "py" | "js" | "ts" | "tsx" | "jsx" | "c" | "cpp" | "h" | "hpp" | "go" | "java"
            | "rb" | "swift" | "zig" | "sh" | "json" | "toml" | "yaml" | "yml" | "html" | "css",
        ) => strings.source_code.to_owned(),
        Some("app") => strings.application.to_owned(),
        Some(other) => format!("{} {}", other.to_uppercase(), strings.kind_file),
        None => strings.document.to_owned(),
    }
}

/// Format a modification time as a local date/time, or "--" if unknown.
pub(crate) fn format_date(modified: Option<SystemTime>) -> String {
    match modified {
        Some(time) => {
            let dt: DateTime<Local> = time.into();
            let pattern = match i18n::locale() {
                i18n::Locale::En => "%b %e, %Y %l:%M %p",
                i18n::Locale::ZhCn => "%Y年%-m月%-d日 %H:%M",
            };
            dt.format(pattern).to_string()
        }
        None => "--".to_string(),
    }
}

/// Human-readable size; directories show "--".
pub(crate) fn format_size(is_dir: bool, size: u64) -> String {
    if is_dir {
        return "--".to_string();
    }
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = size as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{size} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// A short, human label for a path (last component; "/" → "Macintosh HD").
pub(crate) fn path_label(p: &Path) -> String {
    if crate::macos::is_finder_recents(p) {
        return i18n::s().finder_recents.to_owned();
    }
    if p.file_name() == Some(std::ffi::OsStr::new("com~apple~CloudDocs")) {
        return crate::i18n::s().icloud_drive.to_string();
    }
    if let Some(container) = crate::macos::icloud_container_for_docs(p) {
        if let Some(name) = crate::macos::icloud_container_display_name(&container) {
            return name;
        }
    }
    if p == Path::new("/") {
        return "Macintosh HD".to_string();
    }
    p.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}
