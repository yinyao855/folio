use std::cell::RefCell;
use std::sync::atomic::Ordering;

use gpui::App;

use crate::config::save_prefs;
use crate::fs_listing::SHOW_HIDDEN;
use crate::i18n::Language;
use crate::model::{SortKey, ViewMode};

// ----- feature preferences (the General tab toggles) -------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SpacePreviewMode {
    #[default]
    Inspector,
    QuickLook,
}

impl SpacePreviewMode {
    pub(crate) fn inspector_starts_closed(self) -> bool {
        self == Self::QuickLook
    }

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Inspector => "inspector",
            Self::QuickLook => "quicklook",
        }
    }

    pub(crate) fn from_key(value: &str) -> Option<Self> {
        match value.trim() {
            "inspector" => Some(Self::Inspector),
            "quicklook" => Some(Self::QuickLook),
            _ => None,
        }
    }

    pub(crate) fn for_shortcut(self, shift: bool) -> Self {
        match (self, shift) {
            (Self::Inspector, true) => Self::QuickLook,
            (Self::QuickLook, true) => Self::Inspector,
            _ => self,
        }
    }
}

/// User-toggleable features.
#[derive(Clone, Copy)]
pub(crate) struct Prefs {
    pub(crate) language: Language,
    pub(crate) space_preview: SpacePreviewMode,
    /// Show a file preview in the inspector when a file is selected.
    pub(crate) preview: bool,
    /// Show ‹ › page arrows on multi-page PDF previews in the inspector.
    pub(crate) preview_pages: bool,
    /// Show file information in the inspector when a file is selected.
    pub(crate) info: bool,
    /// Show the leading ".." row that goes up one level.
    pub(crate) show_parent: bool,
    /// Collapse the left sidebar to an icon-only rail.
    pub(crate) sidebar_collapsed: bool,
    /// How many Recents to show in the sidebar (0 hides the section).
    pub(crate) recent_limit: usize,
    /// Give the command palette (Cmd+P) its own Up/Down query history.
    pub(crate) palette_history: bool,
    /// Enable custom sidebar "groups" of files/folders.
    pub(crate) groups_enabled: bool,
    /// Show the always-on "Filter" pill in the bottom-right (/ still works).
    pub(crate) show_filter_button: bool,
    /// Show a live frame-rate meter in the top-right (debug; costs some CPU).
    pub(crate) show_fps: bool,
    /// Run user shell-script actions from the Scripts folder in menus.
    pub(crate) script_actions: bool,
    /// SFTP auth: true = delegate to the user's ~/.ssh (config/keys/known_hosts);
    /// false = use the explicit key path saved per server.
    pub(crate) ssh_use_system: bool,
    /// Whether the user has made the first-run SFTP auth choice yet.
    pub(crate) ssh_configured: bool,
    /// Show the expandable "waterfall" folder tree at the bottom of the sidebar.
    pub(crate) waterfall: bool,
    /// Command palette / search window opacity, as a percent (20–100). Lower is
    /// more see-through; the default is nearly opaque so it doesn't read as a
    /// confusing floating pane over the explorer.
    pub(crate) palette_opacity: u8,
    /// Show dotfiles (.DS_Store, .git, …). Off by default, like Finder.
    pub(crate) show_hidden: bool,
    /// Open Settings as a tab in the main window instead of its own window.
    pub(crate) settings_in_tab: bool,
    /// Require a double-click to open a folder in the list/icon views (a single
    /// click only selects it), like Finder. Off by default: a click opens.
    pub(crate) double_click_folders: bool,
    /// Return opens the selected item (folders enter, files open) instead of
    /// renaming it, like orthodox / Windows file managers. Off: Finder-style.
    pub(crate) enter_opens: bool,
    /// "Group by Kind" in the List view (sections per kind). Global: applies to
    /// every tab and pane, and survives restarts.
    pub(crate) group_by_kind: bool,
    /// Keep folders above files when sorting a listing.
    pub(crate) folders_first: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl Prefs {
    /// Space toggles the window's Inspector. Give an empty Inspector a section when opening it.
    pub(crate) fn toggle_inspector(&mut self, closed: &mut bool) {
        if self.preview || self.info {
            *closed = !*closed;
        } else {
            *closed = false;
            self.preview = true;
        }
    }

    const DEFAULT: Self = Self {
        language: Language::System,
        space_preview: SpacePreviewMode::Inspector,
        preview: false,
        preview_pages: true,
        info: false,
        show_parent: true,
        sidebar_collapsed: false,
        recent_limit: 3,
        palette_history: false,
        groups_enabled: false,
        show_filter_button: true,
        show_fps: false,
        script_actions: false,
        ssh_use_system: true,
        ssh_configured: false,
        waterfall: false,
        palette_opacity: 92,
        show_hidden: false,
        settings_in_tab: false,
        double_click_folders: false,
        enter_opens: false,
        group_by_kind: false,
        folders_first: true,
    };
}

#[derive(Clone, Copy)]
pub(crate) struct PrefsGlobal(pub(crate) Prefs);
impl gpui::Global for PrefsGlobal {}

thread_local! {
    static ACTIVE_PREFS: RefCell<Prefs> = const { RefCell::new(Prefs::DEFAULT) };
}

/// The active preferences. Read this anywhere in render code.
pub(crate) fn prefs() -> Prefs {
    ACTIVE_PREFS.with(|p| *p.borrow())
}

/// The command palette's background alpha (0–255) from the opacity pref.
pub(crate) fn palette_alpha() -> u32 {
    let pct = prefs().palette_opacity.clamp(20, 100) as u32;
    pct * 255 / 100
}

pub(crate) fn set_active_prefs(p: Prefs) {
    ACTIVE_PREFS.with(|c| *c.borrow_mut() = p);
}

/// Apply prefs everywhere: update the render copy, persist, store in the global.
pub(crate) fn apply_prefs(p: Prefs, cx: &mut App) {
    SHOW_HIDDEN.store(p.show_hidden, Ordering::Relaxed);
    set_active_prefs(p);
    save_prefs(&p);
    cx.set_global(PrefsGlobal(p));
    crate::refresh_app_menus(cx);
    cx.refresh_windows();
}

/// Stable names for persisting a tab's view and sort (session.txt).
pub(crate) fn view_mode_key(v: ViewMode) -> &'static str {
    match v {
        ViewMode::List => "list",
        ViewMode::Icons => "icons",
        ViewMode::Columns => "columns",
        ViewMode::Gallery => "gallery",
    }
}

pub(crate) fn view_mode_from_key(s: &str) -> Option<ViewMode> {
    Some(match s {
        "list" => ViewMode::List,
        "icons" => ViewMode::Icons,
        "columns" => ViewMode::Columns,
        "gallery" => ViewMode::Gallery,
        _ => return None,
    })
}

pub(crate) fn sort_key_name(k: SortKey) -> &'static str {
    match k {
        SortKey::None => "none",
        SortKey::Name => "name",
        SortKey::Kind => "kind",
        SortKey::Modified => "modified",
        SortKey::Created => "created",
        SortKey::Size => "size",
    }
}

pub(crate) fn sort_key_from_name(s: &str) -> Option<SortKey> {
    Some(match s {
        "none" => SortKey::None,
        "name" => SortKey::Name,
        "kind" => SortKey::Kind,
        "modified" => SortKey::Modified,
        "created" => SortKey::Created,
        "size" => SortKey::Size,
        _ => return None,
    })
}
