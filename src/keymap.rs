use std::cell::RefCell;

use gpui::App;

use crate::i18n;
use crate::config::save_keymap;

// ----- keybindings -----------------------------------------------------------

/// Every rebindable action.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum KeyAction {
    CommandPalette,
    NewTab,
    CloseTab,
    Find,
    SelectAll,
    NewFile,
    NewFolder,
    Rename,
    CopyPath,
    Duplicate,
    MakeAlias,
    MakeSymlink,
    Compress,
    MoveToTrash,
    RevealInFinder,
    Open,
    Refresh,
    SwitchPane,
    Share,
    GetInfo,
    BatchRename,
    Undo,
    Redo,
    ToggleHidden,
    CopyFiles,
    CutFiles,
    PasteFiles,
    PasteMove,
    GoParent,
    OpenNewTab,
    Back,
    Forward,
    DeletePermanently,
    ViewList,
    ViewIcons,
    ViewColumns,
    ViewGallery,
    GoTo,
    GoHome,
    GoDesktop,
    GoDownloads,
    GoDocuments,
    GoApplications,
    NextTab,
    PrevTab,
    QuickLook,
    ShortcutHelp,
    PreviewScrollUp,
    PreviewScrollDown,
    PreviewZoomIn,
    PreviewZoomOut,
    PreviewZoomReset,
    // Command-palette (Cmd+P) text editing. These act only while the palette is
    // open, so they're excluded from the normal (global) key dispatch.
    PaletteCursorStart,
    PaletteCursorEnd,
    PaletteSelectAll,
    PaletteDeleteToStart,
    PaletteHistoryPrev,
    PaletteHistoryNext,
}

impl KeyAction {
    pub(crate) const ALL: &'static [KeyAction] = &[
        KeyAction::CommandPalette,
        KeyAction::NewTab,
        KeyAction::CloseTab,
        KeyAction::Find,
        KeyAction::SelectAll,
        KeyAction::NewFile,
        KeyAction::NewFolder,
        KeyAction::Rename,
        KeyAction::CopyPath,
        KeyAction::Duplicate,
        KeyAction::MakeAlias,
        KeyAction::MakeSymlink,
        KeyAction::Compress,
        KeyAction::MoveToTrash,
        KeyAction::RevealInFinder,
        KeyAction::Open,
        KeyAction::Refresh,
        KeyAction::SwitchPane,
        KeyAction::Share,
        KeyAction::GetInfo,
        KeyAction::BatchRename,
        KeyAction::Undo,
        KeyAction::Redo,
        KeyAction::ToggleHidden,
        KeyAction::CopyFiles,
        KeyAction::CutFiles,
        KeyAction::PasteFiles,
        KeyAction::PasteMove,
        KeyAction::GoParent,
        KeyAction::OpenNewTab,
        KeyAction::Back,
        KeyAction::Forward,
        KeyAction::DeletePermanently,
        KeyAction::ViewList,
        KeyAction::ViewIcons,
        KeyAction::ViewColumns,
        KeyAction::ViewGallery,
        KeyAction::GoTo,
        KeyAction::GoHome,
        KeyAction::GoDesktop,
        KeyAction::GoDownloads,
        KeyAction::GoDocuments,
        KeyAction::GoApplications,
        KeyAction::NextTab,
        KeyAction::PrevTab,
        KeyAction::QuickLook,
        KeyAction::ShortcutHelp,
        KeyAction::PreviewScrollUp,
        KeyAction::PreviewScrollDown,
        KeyAction::PreviewZoomIn,
        KeyAction::PreviewZoomOut,
        KeyAction::PreviewZoomReset,
        KeyAction::PaletteCursorStart,
        KeyAction::PaletteCursorEnd,
        KeyAction::PaletteSelectAll,
        KeyAction::PaletteDeleteToStart,
        KeyAction::PaletteHistoryPrev,
        KeyAction::PaletteHistoryNext,
    ];

    /// Palette actions apply only inside the Cmd+P palette (skipped by the
    /// normal global key dispatch).
    pub(crate) fn is_palette(self) -> bool {
        matches!(
            self,
            KeyAction::PaletteCursorStart
                | KeyAction::PaletteCursorEnd
                | KeyAction::PaletteSelectAll
                | KeyAction::PaletteDeleteToStart
                | KeyAction::PaletteHistoryPrev
                | KeyAction::PaletteHistoryNext
        )
    }

    pub(crate) fn id(self) -> usize {
        Self::ALL.iter().position(|a| *a == self).unwrap()
    }

    /// Stable key used for persistence.
    pub(crate) fn key(self) -> &'static str {
        match self {
            KeyAction::CommandPalette => "command_palette",
            KeyAction::NewTab => "new_tab",
            KeyAction::CloseTab => "close_tab",
            KeyAction::Find => "find",
            KeyAction::SelectAll => "select_all",
            KeyAction::NewFile => "new_file",
            KeyAction::NewFolder => "new_folder",
            KeyAction::Rename => "rename",
            KeyAction::CopyPath => "copy_path",
            KeyAction::Duplicate => "duplicate",
            KeyAction::MakeAlias => "make_alias",
            KeyAction::MakeSymlink => "make_symlink",
            KeyAction::Compress => "compress",
            KeyAction::MoveToTrash => "move_to_trash",
            KeyAction::RevealInFinder => "reveal_in_finder",
            KeyAction::Open => "open",
            KeyAction::Refresh => "refresh",
            KeyAction::SwitchPane => "switch_pane",
            KeyAction::Share => "share",
            KeyAction::GetInfo => "get_info",
            KeyAction::BatchRename => "batch_rename",
            KeyAction::Undo => "undo",
            KeyAction::Redo => "redo",
            KeyAction::ToggleHidden => "toggle_hidden",
            KeyAction::CopyFiles => "copy_files",
            KeyAction::CutFiles => "cut_files",
            KeyAction::PasteFiles => "paste_files",
            KeyAction::PasteMove => "paste_move",
            KeyAction::GoParent => "go_parent",
            KeyAction::OpenNewTab => "open_new_tab",
            KeyAction::Back => "back",
            KeyAction::Forward => "forward",
            KeyAction::DeletePermanently => "delete_permanently",
            KeyAction::ViewList => "view_list",
            KeyAction::ViewIcons => "view_icons",
            KeyAction::ViewColumns => "view_columns",
            KeyAction::ViewGallery => "view_gallery",
            KeyAction::GoTo => "go_to",
            KeyAction::GoHome => "go_home",
            KeyAction::GoDesktop => "go_desktop",
            KeyAction::GoDownloads => "go_downloads",
            KeyAction::GoDocuments => "go_documents",
            KeyAction::GoApplications => "go_applications",
            KeyAction::NextTab => "next_tab",
            KeyAction::PrevTab => "prev_tab",
            KeyAction::QuickLook => "quick_look",
            KeyAction::ShortcutHelp => "shortcut_help",
            KeyAction::PreviewScrollUp => "preview_scroll_up",
            KeyAction::PreviewScrollDown => "preview_scroll_down",
            KeyAction::PreviewZoomIn => "preview_zoom_in",
            KeyAction::PreviewZoomOut => "preview_zoom_out",
            KeyAction::PreviewZoomReset => "preview_zoom_reset",
            KeyAction::PaletteCursorStart => "palette_cursor_start",
            KeyAction::PaletteCursorEnd => "palette_cursor_end",
            KeyAction::PaletteSelectAll => "palette_select_all",
            KeyAction::PaletteDeleteToStart => "palette_delete_to_start",
            KeyAction::PaletteHistoryPrev => "palette_history_prev",
            KeyAction::PaletteHistoryNext => "palette_history_next",
        }
    }

    pub(crate) fn category_label(self) -> &'static str {
        let strings = i18n::s();
        if self.is_palette() { strings.palette_shortcuts } else { strings.shortcuts }
    }

    /// A fixed (non-rebindable) key that also runs this action, shown under its
    /// label in Settings so it isn't a hidden default.
    pub(crate) fn builtin_hint(self) -> Option<&'static str> {
        match self {
            KeyAction::MoveToTrash => Some(i18n::s().trash_builtin_hint),
            KeyAction::GoParent => Some(i18n::s().parent_builtin_hint),
            _ => None,
        }
    }

    /// Human label shown in Settings.
    pub(crate) fn label(self) -> &'static str {
        match self {
            KeyAction::CommandPalette => i18n::s().command_palette_action,
            KeyAction::NewTab => i18n::s().new_tab_action,
            KeyAction::CloseTab => i18n::s().close_tab_action,
            KeyAction::Find => i18n::s().filter_current_folder,
            KeyAction::SelectAll => i18n::s().select_all,
            KeyAction::NewFile => i18n::s().new_file_action,
            KeyAction::NewFolder => i18n::s().new_folder_action,
            KeyAction::Rename => i18n::s().rename,
            KeyAction::CopyPath => i18n::s().copy_path_action,
            KeyAction::Duplicate => i18n::s().duplicate,
            KeyAction::MakeAlias => i18n::s().make_alias_action,
            KeyAction::MakeSymlink => i18n::s().make_symlink_action,
            KeyAction::Compress => i18n::s().compress,
            KeyAction::MoveToTrash => i18n::s().move_to_trash,
            KeyAction::RevealInFinder => i18n::s().reveal_in_finder,
            KeyAction::Open => i18n::s().open,
            KeyAction::Refresh => i18n::s().refresh_action,
            KeyAction::SwitchPane => i18n::s().switch_pane,
            KeyAction::Share => i18n::s().share,
            KeyAction::GetInfo => i18n::s().get_info,
            KeyAction::BatchRename => i18n::s().batch_rename_action,
            KeyAction::Undo => i18n::s().undo_action,
            KeyAction::Redo => i18n::s().redo,
            KeyAction::ToggleHidden => i18n::s().toggle_hidden,
            KeyAction::CopyFiles => i18n::s().copy_files,
            KeyAction::CutFiles => i18n::s().cut_files,
            KeyAction::PasteFiles => i18n::s().paste_files,
            KeyAction::PasteMove => i18n::s().move_pasted_files,
            KeyAction::GoParent => i18n::s().enclosing_folder,
            KeyAction::OpenNewTab => i18n::s().open_folder_new_tab,
            KeyAction::Back => i18n::s().back,
            KeyAction::Forward => i18n::s().forward,
            KeyAction::DeletePermanently => i18n::s().delete_immediately,
            KeyAction::ViewList => i18n::s().view_as_list,
            KeyAction::ViewIcons => i18n::s().view_as_icons,
            KeyAction::ViewColumns => i18n::s().view_as_columns,
            KeyAction::ViewGallery => i18n::s().view_as_gallery,
            KeyAction::GoTo => i18n::s().go_to_folder,
            KeyAction::GoHome => i18n::s().go_home,
            KeyAction::GoDesktop => i18n::s().go_desktop,
            KeyAction::GoDownloads => i18n::s().go_downloads,
            KeyAction::GoDocuments => i18n::s().go_documents,
            KeyAction::GoApplications => i18n::s().go_applications,
            KeyAction::NextTab => i18n::s().next_tab,
            KeyAction::PrevTab => i18n::s().prev_tab,
            KeyAction::QuickLook => i18n::s().quick_look,
            KeyAction::ShortcutHelp => i18n::s().keyboard_shortcuts_action,
            KeyAction::PreviewScrollUp => i18n::s().preview_scroll_up,
            KeyAction::PreviewScrollDown => i18n::s().preview_scroll_down,
            KeyAction::PreviewZoomIn => i18n::s().preview_zoom_in,
            KeyAction::PreviewZoomOut => i18n::s().preview_zoom_out,
            KeyAction::PreviewZoomReset => i18n::s().preview_zoom_reset,
            KeyAction::PaletteCursorStart => i18n::s().palette_cursor_start,
            KeyAction::PaletteCursorEnd => i18n::s().palette_cursor_end,
            KeyAction::PaletteSelectAll => i18n::s().palette_select_all,
            KeyAction::PaletteDeleteToStart => i18n::s().palette_delete_to_start,
            KeyAction::PaletteHistoryPrev => i18n::s().palette_history_prev,
            KeyAction::PaletteHistoryNext => i18n::s().palette_history_next,
        }
    }

    /// Default keystroke (some actions are unbound by default).
    fn default_binding(self) -> Option<&'static str> {
        match self {
            KeyAction::CommandPalette => Some("cmd-p"),
            KeyAction::NewTab => Some("cmd-t"),
            KeyAction::CloseTab => Some("cmd-w"),
            KeyAction::Find => Some("/"),
            KeyAction::SelectAll => Some("cmd-a"),
            KeyAction::Refresh => Some("cmd-r"),
            KeyAction::SwitchPane => Some("alt-tab"),
            KeyAction::Share => Some("cmd-shift-s"),
            KeyAction::GetInfo => Some("cmd-i"),
            KeyAction::BatchRename => Some("cmd-shift-r"),
            KeyAction::Undo => Some("cmd-z"),
            KeyAction::Redo => Some("cmd-shift-z"),
            KeyAction::ToggleHidden => Some("cmd-shift-."),
            KeyAction::Open => Some("cmd-down"),
            KeyAction::MoveToTrash => Some("cmd-backspace"),
            KeyAction::NewFolder => Some("cmd-shift-n"),
            KeyAction::Duplicate => Some("cmd-d"),
            KeyAction::Rename => Some("f2"),
            KeyAction::CopyFiles => Some("cmd-c"),
            KeyAction::CutFiles => Some("cmd-x"),
            KeyAction::PasteFiles => Some("cmd-v"),
            KeyAction::PasteMove => Some("cmd-alt-v"),
            KeyAction::GoParent => Some("cmd-up"),
            KeyAction::OpenNewTab => Some("cmd-enter"),
            KeyAction::Back => Some("cmd-["),
            KeyAction::Forward => Some("cmd-]"),
            KeyAction::DeletePermanently => Some("cmd-alt-backspace"),
            KeyAction::ViewList => Some("cmd-1"),
            KeyAction::ViewIcons => Some("cmd-2"),
            KeyAction::ViewColumns => Some("cmd-3"),
            KeyAction::ViewGallery => Some("cmd-4"),
            KeyAction::GoTo => Some("cmd-shift-g"),
            KeyAction::GoHome => Some("cmd-shift-h"),
            KeyAction::GoDesktop => Some("cmd-shift-d"),
            KeyAction::GoDownloads => Some("cmd-alt-l"),
            KeyAction::GoDocuments => Some("cmd-shift-o"),
            KeyAction::GoApplications => Some("cmd-shift-a"),
            KeyAction::NextTab => Some("ctrl-tab"),
            KeyAction::PrevTab => Some("ctrl-shift-tab"),
            KeyAction::QuickLook => Some("cmd-y"),
            KeyAction::ShortcutHelp => Some("f1"),
            KeyAction::PreviewScrollUp => Some("alt-up"),
            KeyAction::PreviewScrollDown => Some("alt-down"),
            KeyAction::PreviewZoomIn => Some("cmd-="),
            KeyAction::PreviewZoomOut => Some("cmd--"),
            KeyAction::PreviewZoomReset => Some("cmd-0"),
            KeyAction::PaletteCursorStart => Some("cmd-left"),
            KeyAction::PaletteCursorEnd => Some("cmd-right"),
            KeyAction::PaletteSelectAll => Some("cmd-a"),
            KeyAction::PaletteDeleteToStart => Some("ctrl-u"),
            KeyAction::PaletteHistoryPrev => Some("up"),
            KeyAction::PaletteHistoryNext => Some("down"),
            _ => None,
        }
    }
}

/// The active key bindings (one optional keystroke per action).
#[derive(Clone)]
pub(crate) struct Keymap {
    binds: Vec<Option<String>>,
}

impl Keymap {
    pub(crate) fn defaults() -> Self {
        Keymap {
            binds: KeyAction::ALL
                .iter()
                .map(|a| a.default_binding().map(String::from))
                .collect(),
        }
    }
    pub(crate) fn get(&self, a: KeyAction) -> Option<&str> {
        self.binds[a.id()].as_deref()
    }
    pub(crate) fn set(&mut self, a: KeyAction, b: Option<String>) {
        self.binds[a.id()] = b;
    }
    /// Other actions that share `a`'s keystroke in the same context (the
    /// palette's editing keys only act while it's open, so they never clash
    /// with browsing keys), plus a note when it shadows a fixed browsing key.
    pub(crate) fn conflicts(&self, a: KeyAction) -> (Vec<KeyAction>, Option<&'static str>) {
        let Some(ks) = self.get(a) else { return (Vec::new(), None) };
        let others = KeyAction::ALL
            .iter()
            .copied()
            .filter(|o| *o != a && o.is_palette() == a.is_palette() && self.get(*o) == Some(ks))
            .collect();
        // Keys the browser handles itself (they lose to a binding).
        let preview_action = |shift| match crate::prefs::prefs().space_preview.for_shortcut(shift) {
            crate::prefs::SpacePreviewMode::Inspector => i18n::s().fixed_preview,
            crate::prefs::SpacePreviewMode::QuickLook => i18n::s().fixed_quick_look,
        };
        let fixed_keys = [
            ("space", preview_action(false)),
            ("shift-space", preview_action(true)),
            ("enter", i18n::s().fixed_rename_open),
            ("backspace", i18n::s().fixed_parent),
            ("delete", i18n::s().fixed_trash),
            ("escape", i18n::s().fixed_clear_selection),
            ("up", "↑"),
            ("down", "↓"),
            ("left", "←"),
            ("right", "→"),
            ("home", "Home"),
            ("end", "End"),
            ("pageup", "PgUp"),
            ("pagedown", "PgDn"),
        ];
        let fixed = if a.is_palette() { None } else { fixed_keys.iter().find(|(k, _)| *k == ks).map(|(_, l)| *l) };
        (others, fixed)
    }

    /// The action bound to keystroke `ks`, if any.
    pub(crate) fn action_for(&self, ks: &str) -> Option<KeyAction> {
        KeyAction::ALL.iter().copied().find(|a| self.get(*a) == Some(ks))
    }
}

#[derive(Clone)]
pub(crate) struct KeymapGlobal(pub(crate) Keymap);
impl gpui::Global for KeymapGlobal {}

thread_local! {
    static ACTIVE_KEYMAP: RefCell<Keymap> = RefCell::new(Keymap::defaults());
}

pub(crate) fn keymap() -> Keymap {
    ACTIVE_KEYMAP.with(|k| k.borrow().clone())
}

pub(crate) fn set_active_keymap(k: Keymap) {
    ACTIVE_KEYMAP.with(|c| *c.borrow_mut() = k);
}

pub(crate) fn apply_keymap(k: Keymap, cx: &mut App) {
    set_active_keymap(k.clone());
    save_keymap(&k);
    cx.set_global(KeymapGlobal(k));
    cx.refresh_windows();
}

/// Whether `c` counts as part of a "word" for Option+Arrow navigation.
/// Only alphanumerics are word characters, so separators like `_`, `-`, `.`,
/// `/` and spaces are boundaries — e.g. in "helix_vault" a word jump lands on
/// "vault".
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric()
}

/// Char index of the word boundary to the LEFT of `cursor` in `s`: skip any
/// separators immediately left of the cursor, then skip the word before them.
pub(crate) fn prev_word_boundary(s: &str, cursor: usize) -> usize {
    let chars: Vec<char> = s.chars().collect();
    let mut i = cursor.min(chars.len());
    while i > 0 && !is_word_char(chars[i - 1]) {
        i -= 1;
    }
    while i > 0 && is_word_char(chars[i - 1]) {
        i -= 1;
    }
    i
}

/// Char index of the word boundary to the RIGHT of `cursor` in `s`: skip any
/// separators at the cursor, then skip the following word.
pub(crate) fn next_word_boundary(s: &str, cursor: usize) -> usize {
    let chars: Vec<char> = s.chars().collect();
    let len = chars.len();
    let mut i = cursor.min(len);
    while i < len && !is_word_char(chars[i]) {
        i += 1;
    }
    while i < len && is_word_char(chars[i]) {
        i += 1;
    }
    i
}

/// Byte offset of char index `i` in `s` (or `s.len()` if past the end).
pub(crate) fn char_byte(s: &str, i: usize) -> usize {
    s.char_indices().nth(i).map(|(b, _)| b).unwrap_or(s.len())
}

/// Canonical string for a keystroke, e.g. "cmd-shift-p" or "/".
pub(crate) fn canon_keystroke(ks: &gpui::Keystroke) -> String {
    let m = &ks.modifiers;
    // GPUI can report the shifted glyph or IME punctuation for a period shortcut.
    let (key, shift) = if m.platform || m.control || m.alt {
        match ks.key.as_str() {
            ">" | "》" => (".", true),
            "。" => (".", m.shift),
            key => (key, m.shift),
        }
    } else {
        (ks.key.as_str(), m.shift)
    };
    let mut s = String::new();
    if m.platform {
        s.push_str("cmd-");
    }
    if m.control {
        s.push_str("ctrl-");
    }
    if m.alt {
        s.push_str("alt-");
    }
    if shift {
        s.push_str("shift-");
    }
    s.push_str(key);
    s
}

/// Pretty-print a stored keystroke string ("cmd-shift-p") with Mac symbols.
pub(crate) fn pretty_keystroke(s: &str) -> String {
    // Peel modifier prefixes off the front; what's left is the key (which can
    // itself be "-", as in "cmd--").
    let mut out = String::new();
    let mut rest = s;
    loop {
        let sym = [("cmd-", "⌘"), ("ctrl-", "⌃"), ("alt-", "⌥"), ("shift-", "⇧")]
            .iter()
            .find(|(m, _)| rest.starts_with(m) && rest.len() > m.len());
        match sym {
            Some((m, sym)) => {
                out.push_str(sym);
                rest = &rest[m.len()..];
            }
            None => break,
        }
    }
    out.push_str(&key_symbol(rest));
    out
}

fn key_symbol(k: &str) -> String {
    match k {
        "enter" => "↩".into(),
        "escape" => "⎋".into(),
        "backspace" => "⌫".into(),
        "delete" => "⌦".into(),
        "up" => "↑".into(),
        "down" => "↓".into(),
        "left" => "←".into(),
        "right" => "→".into(),
        "space" => "␣".into(),
        "tab" => "⇥".into(),
        o => o.to_uppercase(),
    }
}

/// UTF-16 offset of char index `ci` in `s` (macOS text input speaks UTF-16).
pub(crate) fn utf16_at(s: &str, ci: usize) -> usize {
    s.chars().take(ci).map(char::len_utf16).sum()
}
