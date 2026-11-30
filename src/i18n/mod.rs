//! Display strings and locale selection. Persistence keys belong to their
//! respective models and are independent of the display language.

mod en;
mod zh_cn;

use crate::prefs::prefs;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Language {
    System,
    En,
    ZhCn,
}

impl Language {
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::En => "en",
            Self::ZhCn => "zh-CN",
        }
    }

    pub(crate) fn from_key(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "system" => Some(Self::System),
            "en" => Some(Self::En),
            "zh-cn" | "zh_cn" | "zh" => Some(Self::ZhCn),
            _ => None,
        }
    }

    pub(crate) fn resolve(self) -> Locale {
        match self {
            Self::System => detect_system_locale(),
            Self::En => Locale::En,
            Self::ZhCn => Locale::ZhCn,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Locale {
    En,
    ZhCn,
}

pub(crate) fn parse_locale_tag(tag: &str) -> Locale {
    if tag
        .trim()
        .as_bytes()
        .get(..2)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"zh"))
    {
        Locale::ZhCn
    } else {
        Locale::En
    }
}

#[cfg(test)]
pub(crate) fn detect_system_locale() -> Locale {
    Locale::En
}

#[cfg(not(test))]
pub(crate) fn detect_system_locale() -> Locale {
    static SYSTEM_LOCALE: std::sync::OnceLock<Locale> = std::sync::OnceLock::new();
    *SYSTEM_LOCALE.get_or_init(|| {
        if let Ok(tag) = std::env::var("FOLIO_LANG") {
            if !tag.trim().is_empty() {
                return parse_locale_tag(&tag);
            }
        }
        for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(tag) = std::env::var(key) {
                let tag = tag.trim();
                if !tag.is_empty()
                    && !tag.eq_ignore_ascii_case("C")
                    && !tag.eq_ignore_ascii_case("POSIX")
                {
                    return parse_locale_tag(tag);
                }
            }
        }
        #[cfg(target_os = "macos")]
        if let Some(locale) = macos_preferred_locale() {
            return locale;
        }
        Locale::En
    })
}

#[cfg(all(not(test), target_os = "macos"))]
fn macos_preferred_locale() -> Option<Locale> {
    use std::ffi::{c_char, c_void, CStr};

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFLocaleCopyPreferredLanguages() -> *const c_void;
        fn CFArrayGetCount(array: *const c_void) -> isize;
        fn CFArrayGetValueAtIndex(array: *const c_void, index: isize) -> *const c_void;
        fn CFStringGetCString(
            string: *const c_void,
            buffer: *mut c_char,
            size: isize,
            encoding: u32,
        ) -> u8;
        fn CFRelease(value: *const c_void);
    }

    const UTF8_ENCODING: u32 = 0x0800_0100;
    let mut buffer = [0 as c_char; 256];
    // The array owns its borrowed string until CFRelease. A successful
    // CFStringGetCString writes a NUL-terminated string within the buffer.
    let copied = unsafe {
        let languages = CFLocaleCopyPreferredLanguages();
        if languages.is_null() {
            return None;
        }
        let copied = if CFArrayGetCount(languages) > 0 {
            let first = CFArrayGetValueAtIndex(languages, 0);
            !first.is_null()
                && CFStringGetCString(
                    first,
                    buffer.as_mut_ptr(),
                    buffer.len() as isize,
                    UTF8_ENCODING,
                ) != 0
        } else {
            false
        };
        CFRelease(languages);
        copied
    };
    if copied {
        let tag = unsafe { CStr::from_ptr(buffer.as_ptr()) }.to_str().ok()?;
        Some(parse_locale_tag(tag))
    } else {
        None
    }
}

pub(crate) fn locale() -> Locale {
    prefs().language.resolve()
}

pub(crate) fn strings_for(locale: Locale) -> &'static Strings {
    match locale {
        Locale::En => &en::STRINGS,
        Locale::ZhCn => &zh_cn::STRINGS,
    }
}

pub(crate) fn s() -> &'static Strings {
    strings_for(locale())
}

pub(crate) struct Strings {
    pub(crate) folio: &'static str,
    pub(crate) settings: &'static str,
    pub(crate) settings_menu: &'static str,
    pub(crate) quit_folio: &'static str,
    pub(crate) file_menu: &'static str,
    pub(crate) view_menu: &'static str,
    pub(crate) go_menu: &'static str,
    pub(crate) home: &'static str,
    pub(crate) applications: &'static str,
    pub(crate) computer: &'static str,
    pub(crate) as_list: &'static str,
    pub(crate) as_icons: &'static str,
    pub(crate) as_columns: &'static str,
    pub(crate) as_gallery: &'static str,
    pub(crate) toggle_sidebar: &'static str,
    pub(crate) search_menu: &'static str,
    pub(crate) language: &'static str,
    pub(crate) language_system: &'static str,
    pub(crate) language_en: &'static str,
    pub(crate) language_zh_cn: &'static str,
    pub(crate) general: &'static str,
    pub(crate) keybinds: &'static str,
    pub(crate) customization: &'static str,
    pub(crate) explorer: &'static str,
    pub(crate) inspector: &'static str,
    pub(crate) command_palette: &'static str,
    pub(crate) sidebar: &'static str,
    pub(crate) connections: &'static str,
    pub(crate) script_actions: &'static str,
    pub(crate) software_update: &'static str,
    pub(crate) developer: &'static str,
    pub(crate) theme: &'static str,
    pub(crate) colors: &'static str,
    pub(crate) menu: &'static str,
    pub(crate) app_icon: &'static str,
    pub(crate) icon_pack: &'static str,
    pub(crate) search_window_opacity: &'static str,
    pub(crate) search_opacity_desc: &'static str,
    pub(crate) scripts_folder: &'static str,
    pub(crate) open_scripts_folder: &'static str,
    pub(crate) use_ssh_config: &'static str,
    pub(crate) ssh_config_desc: &'static str,
    pub(crate) no_saved_servers: &'static str,
    pub(crate) remove: &'static str,
    pub(crate) general_desc: &'static str,
    pub(crate) explorer_desc: &'static str,
    pub(crate) settings_in_tab: &'static str,
    pub(crate) settings_in_tab_desc: &'static str,
    pub(crate) show_parent: &'static str,
    pub(crate) show_parent_desc: &'static str,
    pub(crate) show_hidden_files: &'static str,
    pub(crate) show_hidden_files_desc: &'static str,
    pub(crate) folders_first: &'static str,
    pub(crate) folders_first_desc: &'static str,
    pub(crate) double_click_folders: &'static str,
    pub(crate) double_click_folders_desc: &'static str,
    pub(crate) return_opens: &'static str,
    pub(crate) return_opens_desc: &'static str,
    pub(crate) open_folders_in_folio: &'static str,
    pub(crate) open_folders_in_folio_desc: &'static str,
    pub(crate) filter_button: &'static str,
    pub(crate) filter_button_desc: &'static str,
    pub(crate) terminal_mode: &'static str,
    pub(crate) terminal_mode_desc: &'static str,
    pub(crate) terminal_history: &'static str,
    pub(crate) terminal_history_desc: &'static str,
    pub(crate) inspector_desc: &'static str,
    pub(crate) preview: &'static str,
    pub(crate) preview_desc: &'static str,
    pub(crate) preview_page_controls: &'static str,
    pub(crate) preview_page_controls_desc: &'static str,
    pub(crate) information: &'static str,
    pub(crate) information_desc: &'static str,
    pub(crate) command_palette_desc: &'static str,
    pub(crate) palette_history: &'static str,
    pub(crate) palette_history_desc: &'static str,
    pub(crate) sidebar_groups: &'static str,
    pub(crate) sidebar_groups_desc: &'static str,
    pub(crate) waterfall_tree: &'static str,
    pub(crate) waterfall_tree_desc: &'static str,
    pub(crate) recent_folders: &'static str,
    pub(crate) recent_folders_desc: &'static str,
    pub(crate) off: &'static str,
    pub(crate) connections_desc: &'static str,
    pub(crate) script_actions_desc: &'static str,
    pub(crate) run_script_actions: &'static str,
    pub(crate) run_script_actions_desc: &'static str,
    pub(crate) developer_desc: &'static str,
    pub(crate) fps_meter: &'static str,
    pub(crate) fps_meter_desc: &'static str,
    pub(crate) reset_general: &'static str,
    pub(crate) checking: &'static str,
    pub(crate) up_to_date: &'static str,
    pub(crate) github_unreachable: &'static str,
    pub(crate) check_for_updates: &'static str,
    pub(crate) check_again: &'static str,
    pub(crate) try_again: &'static str,
    pub(crate) install_and_relaunch: &'static str,
    pub(crate) update_desc: &'static str,
    pub(crate) record_keys: &'static str,
    pub(crate) unbound: &'static str,
    pub(crate) keybinds_desc: &'static str,
    pub(crate) shortcuts: &'static str,
    pub(crate) reset_keybinds: &'static str,
    pub(crate) menu_preview: &'static str,
    pub(crate) icon_bg_desc: &'static str,
    pub(crate) upload_background: &'static str,
    pub(crate) choose_background_image: &'static str,
    pub(crate) reset: &'static str,
    pub(crate) using_macos_icons: &'static str,
    pub(crate) choose_folder: &'static str,
    pub(crate) choose_icon_pack: &'static str,
    pub(crate) use_macos_icons: &'static str,
    pub(crate) icon_pack_format: &'static str,
    pub(crate) customization_desc: &'static str,
    pub(crate) theme_desc: &'static str,
    pub(crate) colors_desc: &'static str,
    pub(crate) background: &'static str,
    pub(crate) background_desc: &'static str,
    pub(crate) text: &'static str,
    pub(crate) text_desc: &'static str,
    pub(crate) mouseover: &'static str,
    pub(crate) mouseover_desc: &'static str,
    pub(crate) menu_desc: &'static str,
    pub(crate) menu_color: &'static str,
    pub(crate) menu_color_desc: &'static str,
    pub(crate) menu_text_color: &'static str,
    pub(crate) menu_text_color_desc: &'static str,
    pub(crate) opacity: &'static str,
    pub(crate) menu_opacity_desc: &'static str,
    pub(crate) text_size: &'static str,
    pub(crate) menu_text_size_desc: &'static str,
    pub(crate) app_icon_desc: &'static str,
    pub(crate) icon_pack_desc: &'static str,
    pub(crate) reset_customization: &'static str,
    pub(crate) command_palette_action: &'static str,
    pub(crate) new_tab_action: &'static str,
    pub(crate) close_tab_action: &'static str,
    pub(crate) filter_current_folder: &'static str,
    pub(crate) select_all: &'static str,
    pub(crate) new_file_action: &'static str,
    pub(crate) new_folder_action: &'static str,
    pub(crate) copy_path_action: &'static str,
    pub(crate) make_alias_action: &'static str,
    pub(crate) make_symlink_action: &'static str,
    pub(crate) refresh_action: &'static str,
    pub(crate) switch_pane: &'static str,
    pub(crate) batch_rename_action: &'static str,
    pub(crate) undo_action: &'static str,
    pub(crate) redo: &'static str,
    pub(crate) toggle_hidden: &'static str,
    pub(crate) copy_files: &'static str,
    pub(crate) cut_files: &'static str,
    pub(crate) paste_files: &'static str,
    pub(crate) move_pasted_files: &'static str,
    pub(crate) enclosing_folder: &'static str,
    pub(crate) open_folder_new_tab: &'static str,
    pub(crate) back: &'static str,
    pub(crate) forward: &'static str,
    pub(crate) delete_immediately: &'static str,
    pub(crate) view_as_list: &'static str,
    pub(crate) view_as_icons: &'static str,
    pub(crate) view_as_columns: &'static str,
    pub(crate) view_as_gallery: &'static str,
    pub(crate) go_to_folder: &'static str,
    pub(crate) go_home: &'static str,
    pub(crate) go_desktop: &'static str,
    pub(crate) go_downloads: &'static str,
    pub(crate) go_documents: &'static str,
    pub(crate) go_applications: &'static str,
    pub(crate) next_tab: &'static str,
    pub(crate) prev_tab: &'static str,
    pub(crate) quick_look: &'static str,
    pub(crate) keyboard_shortcuts_action: &'static str,
    pub(crate) preview_scroll_up: &'static str,
    pub(crate) preview_scroll_down: &'static str,
    pub(crate) preview_zoom_in: &'static str,
    pub(crate) preview_zoom_out: &'static str,
    pub(crate) preview_zoom_reset: &'static str,
    pub(crate) palette_cursor_start: &'static str,
    pub(crate) palette_cursor_end: &'static str,
    pub(crate) palette_select_all: &'static str,
    pub(crate) palette_delete_to_start: &'static str,
    pub(crate) palette_history_prev: &'static str,
    pub(crate) palette_history_next: &'static str,
    pub(crate) trash_builtin_hint: &'static str,
    pub(crate) parent_builtin_hint: &'static str,
    pub(crate) fixed_preview: &'static str,
    pub(crate) fixed_quick_look: &'static str,
    pub(crate) fixed_rename_open: &'static str,
    pub(crate) fixed_parent: &'static str,
    pub(crate) fixed_trash: &'static str,
    pub(crate) fixed_clear_selection: &'static str,
    pub(crate) none: &'static str,
    pub(crate) name: &'static str,
    pub(crate) kind: &'static str,
    pub(crate) date_modified: &'static str,
    pub(crate) date_created: &'static str,
    pub(crate) size: &'static str,
    pub(crate) group_folders: &'static str,
    pub(crate) group_images: &'static str,
    pub(crate) group_pdf: &'static str,
    pub(crate) group_documents: &'static str,
    pub(crate) group_audio: &'static str,
    pub(crate) group_video: &'static str,
    pub(crate) group_videos: &'static str,
    pub(crate) group_office: &'static str,
    pub(crate) group_archives: &'static str,
    pub(crate) group_code: &'static str,
    pub(crate) group_text_code: &'static str,
    pub(crate) group_applications: &'static str,
    pub(crate) other: &'static str,
    pub(crate) empty_name: &'static str,
    pub(crate) invalid_name_characters: &'static str,
    pub(crate) name_taken: &'static str,
    pub(crate) directory: &'static str,
    pub(crate) microsoft_excel: &'static str,
    pub(crate) microsoft_word: &'static str,
    pub(crate) microsoft_powerpoint: &'static str,
    pub(crate) pdf_document: &'static str,
    pub(crate) text_document: &'static str,
    pub(crate) csv_file: &'static str,
    pub(crate) dwg_file: &'static str,
    pub(crate) dxf_file: &'static str,
    pub(crate) jpeg_image: &'static str,
    pub(crate) source_code: &'static str,
    pub(crate) application: &'static str,
    pub(crate) document: &'static str,
    pub(crate) new_tab: &'static str,
    pub(crate) new_file: &'static str,
    pub(crate) new_folder: &'static str,
    pub(crate) new_menu: &'static str,
    pub(crate) new_text_doc: &'static str,
    pub(crate) new_markdown_doc: &'static str,
    pub(crate) new_word_doc: &'static str,
    pub(crate) new_excel_doc: &'static str,
    pub(crate) new_ppt_doc: &'static str,
    pub(crate) new_custom_file: &'static str,
    pub(crate) open_templates_folder: &'static str,
    pub(crate) open_templates_failed: &'static str,
    pub(crate) new_custom_file_title: &'static str,
    pub(crate) new_custom_file_placeholder: &'static str,
    pub(crate) new_custom_file_empty: &'static str,
    pub(crate) new_custom_file_local_only: &'static str,
    pub(crate) new_item_requires_folder: &'static str,
    pub(crate) new_file_failed: &'static str,
    pub(crate) new_name_check_failed: &'static str,
    pub(crate) new_folder_description: &'static str,
    pub(crate) new_template_description: &'static str,
    pub(crate) new_custom_file_description: &'static str,
    pub(crate) untitled_text: &'static str,
    pub(crate) untitled_markdown: &'static str,
    pub(crate) untitled_word: &'static str,
    pub(crate) untitled_excel: &'static str,
    pub(crate) untitled_ppt: &'static str,
    pub(crate) close_tab: &'static str,
    pub(crate) move_to_trash: &'static str,
    pub(crate) rename: &'static str,
    pub(crate) open: &'static str,
    pub(crate) copy: &'static str,
    pub(crate) copy_path: &'static str,
    pub(crate) copy_paths: &'static str,
    pub(crate) duplicate: &'static str,
    pub(crate) make_alias: &'static str,
    pub(crate) make_symlink: &'static str,
    pub(crate) make_symlink_other_pane: &'static str,
    pub(crate) compress: &'static str,
    pub(crate) share: &'static str,
    pub(crate) get_info: &'static str,
    pub(crate) reveal_in_finder: &'static str,
    pub(crate) remove_bookmark: &'static str,
    pub(crate) add_to_bookmarks: &'static str,
    pub(crate) add_to_group: &'static str,
    pub(crate) tags: &'static str,
    pub(crate) quick_actions: &'static str,
    pub(crate) services: &'static str,
    pub(crate) sort_by: &'static str,
    pub(crate) group_by_kind: &'static str,
    pub(crate) icloud_drive: &'static str,
    pub(crate) close_inspector: &'static str,
    pub(crate) confirm_drop_title: &'static str,
    pub(crate) move_destination: &'static str,
    pub(crate) cancel_move: &'static str,
    pub(crate) confirm_move: &'static str,
    pub(crate) cancel: &'static str,
    pub(crate) delete: &'static str,
    pub(crate) delete_irreversible: &'static str,
    pub(crate) delete_recoverable: &'static str,
    pub(crate) move_selection: &'static str,
    pub(crate) extend_selection: &'static str,
    pub(crate) first_last_item: &'static str,
    pub(crate) page_up_down: &'static str,
    pub(crate) toggle_preview: &'static str,
    pub(crate) system_quick_look: &'static str,
    pub(crate) open_selection: &'static str,
    pub(crate) clear_selection: &'static str,
    pub(crate) filter_this_folder: &'static str,
    pub(crate) type_any_letter: &'static str,
    pub(crate) palette_result_actions: &'static str,
    pub(crate) palette_result_keys: &'static str,
    pub(crate) shortcut_help: &'static str,
    pub(crate) shortcut_help_hint: &'static str,
    pub(crate) type_to_filter: &'static str,
    pub(crate) open_with: &'static str,
    pub(crate) sync_now: &'static str,
    pub(crate) download_contents: &'static str,
    pub(crate) download_now: &'static str,
    pub(crate) free_up_folder_space: &'static str,
    pub(crate) free_up_space: &'static str,
    pub(crate) extract_here: &'static str,
    pub(crate) show_package_contents: &'static str,
    pub(crate) open_download: &'static str,
    pub(crate) download_to_downloads: &'static str,
    pub(crate) delete_from_server: &'static str,
    pub(crate) no_applications: &'static str,
    pub(crate) no_groups: &'static str,
    pub(crate) red: &'static str,
    pub(crate) orange: &'static str,
    pub(crate) yellow: &'static str,
    pub(crate) green: &'static str,
    pub(crate) blue: &'static str,
    pub(crate) purple: &'static str,
    pub(crate) gray: &'static str,
    pub(crate) rotate_left: &'static str,
    pub(crate) rotate_right: &'static str,
    pub(crate) markup: &'static str,
    pub(crate) create_pdf: &'static str,
    pub(crate) convert_jpeg: &'static str,
    pub(crate) convert_png: &'static str,
    pub(crate) convert_heic: &'static str,
    pub(crate) remove_background: &'static str,
    pub(crate) no_quick_actions: &'static str,
    pub(crate) desktop_picture: &'static str,
    pub(crate) no_services: &'static str,
    pub(crate) untitled_folder: &'static str,
    pub(crate) untitled_file: &'static str,
    pub(crate) calculating: &'static str,
    pub(crate) where_label: &'static str,
    pub(crate) created: &'static str,
    pub(crate) modified: &'static str,
    pub(crate) last_opened: &'static str,
    pub(crate) dimensions: &'static str,
    pub(crate) color_space: &'static str,
    pub(crate) signed: &'static str,
    pub(crate) owner: &'static str,
    pub(crate) permissions: &'static str,
    pub(crate) path_copied: &'static str,
    pub(crate) done: &'static str,
    pub(crate) find: &'static str,
    pub(crate) replace_with: &'static str,
    pub(crate) after_name: &'static str,
    pub(crate) before_name: &'static str,
    pub(crate) start_at: &'static str,
    pub(crate) replace_text: &'static str,
    pub(crate) add_text: &'static str,
    pub(crate) number: &'static str,
    pub(crate) nothing_to_undo: &'static str,
    pub(crate) nothing_to_redo: &'static str,
    pub(crate) preparing: &'static str,
    pub(crate) name_no_slash: &'static str,
    pub(crate) name_no_colon: &'static str,
    pub(crate) name_reserved: &'static str,
    pub(crate) name_too_long: &'static str,
    pub(crate) name_already_here: &'static str,
    pub(crate) shortcut_footer: &'static str,
    pub(crate) update: &'static str,
    pub(crate) download_manually: &'static str,
    pub(crate) copy_current_directory: &'static str,
    pub(crate) path_not_found: &'static str,
    pub(crate) open_folder: &'static str,
    pub(crate) open_new_tab: &'static str,
    pub(crate) open_file: &'static str,
    pub(crate) show_enclosing_folder: &'static str,
    pub(crate) showing_hidden: &'static str,
    pub(crate) hiding_hidden: &'static str,
    pub(crate) nothing_to_paste: &'static str,
    pub(crate) cut: &'static str,
    pub(crate) cut_cancelled: &'static str,
    pub(crate) already_in_folder: &'static str,
    pub(crate) conflict_title: &'static str,
    pub(crate) conflict_source: &'static str,
    pub(crate) conflict_existing: &'static str,
    pub(crate) conflict_apply_all: &'static str,
    pub(crate) conflict_replace: &'static str,
    pub(crate) conflict_keep_both: &'static str,
    pub(crate) conflict_skip: &'static str,
    pub(crate) paste_skipped: &'static str,
    pub(crate) replace_self: &'static str,
    pub(crate) palette_placeholder: &'static str,
    pub(crate) run: &'static str,
    pub(crate) actions: &'static str,
    pub(crate) navigate: &'static str,
    pub(crate) close: &'static str,
    pub(crate) indexing: &'static str,
    pub(crate) partial_index: &'static str,
    pub(crate) filter_placeholder: &'static str,
    pub(crate) filter: &'static str,
    pub(crate) searching: &'static str,
    pub(crate) open_folio_settings: &'static str,
    pub(crate) no_preview: &'static str,
    pub(crate) loading_preview: &'static str,
    pub(crate) preview_text_limit: &'static str,
    pub(crate) preview_rows_limit: &'static str,
    pub(crate) no_open_tabs: &'static str,
    pub(crate) no_open_tabs_hint: &'static str,
    pub(crate) new_tab_button: &'static str,
    pub(crate) drop_to_split: &'static str,
    pub(crate) empty_folder: &'static str,
    pub(crate) media_unplayable: &'static str,
    pub(crate) fit: &'static str,
    pub(crate) loading: &'static str,
    pub(crate) signature: &'static str,
    pub(crate) quick_connect: &'static str,
    pub(crate) credentials: &'static str,
    pub(crate) recent: &'static str,
    pub(crate) server_address_hint: &'static str,
    pub(crate) optional_name: &'static str,
    pub(crate) host: &'static str,
    pub(crate) username: &'static str,
    pub(crate) optional_port: &'static str,
    pub(crate) password: &'static str,
    pub(crate) password_keychain_hint: &'static str,
    pub(crate) connect_to_server: &'static str,
    pub(crate) connect_to_server_menu: &'static str,
    pub(crate) reconnect_on_launch: &'static str,
    pub(crate) connect: &'static str,
    pub(crate) connect_over_ssh: &'static str,
    pub(crate) ssh_auth_prompt: &'static str,
    pub(crate) ssh_use_existing_desc: &'static str,
    pub(crate) ssh_per_server: &'static str,
    pub(crate) ssh_per_server_desc: &'static str,
    pub(crate) group_name: &'static str,
    pub(crate) new_group: &'static str,
    pub(crate) create: &'static str,
    pub(crate) move_up: &'static str,
    pub(crate) move_down: &'static str,
    pub(crate) delete_group: &'static str,
    pub(crate) remove_from_group: &'static str,
    pub(crate) eject: &'static str,
    pub(crate) edit: &'static str,
    pub(crate) duplicate_tab: &'static str,
    pub(crate) close_other_tabs: &'static str,
    pub(crate) no_actions: &'static str,
    pub(crate) terminal_placeholder: &'static str,
    pub(crate) sidebar_waterfall: &'static str,
    pub(crate) finder_recents: &'static str,
    pub(crate) show_in_enclosing_folder: &'static str,
    pub(crate) refresh: &'static str,
    pub(crate) sidebar_favorites: &'static str,
    pub(crate) fda_title: &'static str,
    pub(crate) fda_body: &'static str,
    pub(crate) fda_later: &'static str,
    pub(crate) fda_settings: &'static str,
    pub(crate) finder_favorites_access: &'static str,
    pub(crate) finder_favorites_access_tip: &'static str,
    pub(crate) cloud_storage_access: &'static str,
    pub(crate) cloud_storage_access_tip: &'static str,
    pub(crate) sidebar_access_icon: &'static str,
    pub(crate) sidebar_bookmarks: &'static str,
    pub(crate) sidebar_recents: &'static str,
    pub(crate) sidebar_cloud: &'static str,
    pub(crate) sidebar_servers: &'static str,
    pub(crate) no_subfolders: &'static str,
    pub(crate) expand_sidebar: &'static str,
    pub(crate) collapse_sidebar: &'static str,
    pub(crate) pin_current_folder: &'static str,
    pub(crate) pin_folder_hint: &'static str,
    pub(crate) add_to_group_hint: &'static str,
    pub(crate) no_recent_folders: &'static str,
    pub(crate) desktop: &'static str,
    pub(crate) downloads: &'static str,
    pub(crate) pictures: &'static str,
    pub(crate) music: &'static str,
    pub(crate) movies: &'static str,
    pub(crate) search_tooltip: &'static str,
    pub(crate) new_folder_tooltip: &'static str,
    pub(crate) trash_tooltip: &'static str,
    pub(crate) trash_select_tooltip: &'static str,
    pub(crate) sort_column_tooltip: &'static str,
    pub(crate) share_tooltip: &'static str,
    pub(crate) share_select_tooltip: &'static str,
    pub(crate) list: &'static str,
    pub(crate) icons: &'static str,
    pub(crate) columns: &'static str,
    pub(crate) gallery: &'static str,
    pub(crate) list_view: &'static str,
    pub(crate) icon_view: &'static str,
    pub(crate) column_view: &'static str,
    pub(crate) gallery_view: &'static str,
    pub(crate) settings_with_icon: &'static str,
    pub(crate) select_an_item: &'static str,
    pub(crate) title: &'static str,
    pub(crate) artist: &'static str,
    pub(crate) album: &'static str,
    pub(crate) duration: &'static str,
    pub(crate) codecs: &'static str,
    pub(crate) bit_rate: &'static str,
    pub(crate) sample_rate: &'static str,
    pub(crate) channels: &'static str,
    pub(crate) mono: &'static str,
    pub(crate) stereo: &'static str,
    pub(crate) grayscale: &'static str,
    pub(crate) grayscale_alpha: &'static str,
    pub(crate) rgb: &'static str,
    pub(crate) rgb_alpha: &'static str,
    pub(crate) not_signed: &'static str,
    pub(crate) folder_actions: &'static str,
    pub(crate) partial_move: &'static str,
    pub(crate) kind_image: &'static str,
    pub(crate) kind_video: &'static str,
    pub(crate) kind_audio: &'static str,
    pub(crate) kind_archive: &'static str,
    pub(crate) kind_file: &'static str,
    pub(crate) palette_shortcuts: &'static str,
    pub(crate) shift_arrows: &'static str,
    pub(crate) space_key: &'static str,
    pub(crate) shift_space_key: &'static str,
    pub(crate) bundle_missing: &'static str,
    pub(crate) unit_pixels: &'static str,
    pub(crate) self_copy: &'static str,
    pub(crate) move_sources_retained: &'static str,
    pub(crate) undo_cancelled: &'static str,
    pub(crate) restore_failed: &'static str,
    pub(crate) server_example: &'static str,
    pub(crate) update_download_failed: &'static str,
    pub(crate) update_mount_failed: &'static str,
    pub(crate) update_volume_missing: &'static str,
    pub(crate) update_app_missing: &'static str,
    pub(crate) update_invalid_signature: &'static str,
    pub(crate) update_not_notarized: &'static str,
    pub(crate) update_unexpected_signer: &'static str,
}

pub(crate) fn kind_category_display(key: &str) -> &'static str {
    let strings = s();
    match key {
        "Folders" => strings.group_folders,
        "Images" => strings.group_images,
        "PDF" => strings.group_pdf,
        "Documents" => strings.group_documents,
        "Audio" => strings.group_audio,
        "Video" => strings.group_video,
        "Videos" => strings.group_videos,
        "Office" => strings.group_office,
        "Archives" => strings.group_archives,
        "Code" => strings.group_code,
        "Text & Code" => strings.group_text_code,
        "Applications" => strings.applications,
        "Apps & Installers" => strings.group_applications,
        _ => strings.other,
    }
}

pub(crate) fn favorite_display(slug: &str) -> &'static str {
    let strings = s();
    match slug {
        "recents" => strings.finder_recents,
        "home" => strings.home,
        "applications" => strings.applications,
        "desktop" => strings.desktop,
        "documents" => strings.group_documents,
        "downloads" => strings.downloads,
        "pictures" => strings.pictures,
        "music" => strings.music,
        "movies" => strings.movies,
        _ => strings.other,
    }
}

pub(crate) fn fmt_new_template_command(label: &str, ext: &str) -> String {
    match locale() {
        Locale::En => format!("{} {label} (.{ext})", s().new_menu),
        Locale::ZhCn => format!("{}{label}（.{ext}）", s().new_menu),
    }
}

pub(crate) fn fmt_items(n: usize) -> String {
    match locale() {
        Locale::En => format!("{n} item{}", plural(n)),
        Locale::ZhCn => format!("{n} 个项目"),
    }
}

pub(crate) fn fmt_folders(n: usize) -> String {
    match locale() {
        Locale::En => format!("{n} folder{}", plural(n)),
        Locale::ZhCn => format!("{n} 个文件夹"),
    }
}

pub(crate) fn fmt_files(n: usize) -> String {
    match locale() {
        Locale::En => format!("{n} file{}", plural(n)),
        Locale::ZhCn => format!("{n} 个文件"),
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

fn list_separator() -> &'static str {
    match locale() {
        Locale::En => ", ",
        Locale::ZhCn => "、",
    }
}

pub(crate) fn fmt_selected_summary(
    folders: usize,
    files: usize,
    selected: usize,
    bytes: Option<&str>,
    total: usize,
) -> String {
    let parts = [
        (folders > 0).then(|| fmt_folders(folders)),
        (files > 0).then(|| fmt_files(files)),
    ];
    let what = if folders == 0 && files == 0 {
        fmt_items(selected)
    } else {
        parts
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(list_separator())
    };
    match (locale(), bytes) {
        (Locale::En, Some(bytes)) => format!("{what} selected ({bytes}) of {total}"),
        (Locale::En, None) => format!("{what} selected of {total}"),
        (Locale::ZhCn, Some(bytes)) => format!("已选择 {what}（{bytes}），共 {total} 个项目"),
        (Locale::ZhCn, None) => format!("已选择 {what}，共 {total} 个项目"),
    }
}

pub(crate) fn fmt_delete_confirm_title(permanent: bool, n: usize) -> String {
    fmt_delete_confirm_target(permanent, &fmt_items(n))
}

pub(crate) fn fmt_delete_confirm_name(permanent: bool, name: &str) -> String {
    fmt_delete_confirm_target(permanent, &format!("“{name}”"))
}

fn fmt_delete_confirm_target(permanent: bool, target: &str) -> String {
    match (locale(), permanent) {
        (Locale::En, true) => format!("Delete {target} immediately?"),
        (Locale::En, false) => format!("Move {target} to the Trash?"),
        (Locale::ZhCn, true) => format!("要立即删除{target}吗？"),
        (Locale::ZhCn, false) => format!("要将{target}移到废纸篓吗？"),
    }
}

pub(crate) fn fmt_transfer_label(moving: bool, n: usize, destination: &str) -> String {
    let items = fmt_items(n);
    match (locale(), moving) {
        (Locale::En, true) => format!("Moving {items} to {destination}"),
        (Locale::En, false) => format!("Copying {items} to {destination}"),
        (Locale::ZhCn, true) => format!("正在将 {items}移到“{destination}”"),
        (Locale::ZhCn, false) => format!("正在将 {items}拷贝到“{destination}”"),
    }
}

pub(crate) fn fmt_paste_label(n: usize, into_folder: bool) -> String {
    match (locale(), into_folder) {
        (Locale::En, true) => {
            let suffix = plural(n);
            format!("Paste {n} Item{suffix} Into Folder")
        }
        (Locale::En, false) => {
            let suffix = plural(n);
            format!("Paste {n} Item{suffix}")
        }
        (Locale::ZhCn, true) => format!("将 {n} 个项目粘贴到文件夹"),
        (Locale::ZhCn, false) => format!("粘贴 {n} 个项目"),
    }
}

pub(crate) fn fmt_clipboard_notice(cut: bool, n: usize) -> String {
    if cut {
        return fmt_cut_items(n);
    }
    let items = fmt_items(n);
    match locale() {
        Locale::En => format!("Copied {items}"),
        Locale::ZhCn => format!("已拷贝 {items}"),
    }
}

pub(crate) fn fmt_open_with_default(name: &str, is_default: bool) -> String {
    if !is_default {
        return name.to_owned();
    }
    match locale() {
        Locale::En => format!("{name} (default)"),
        Locale::ZhCn => format!("{name}（默认）"),
    }
}

pub(crate) fn fmt_cloud_status(provider: &str, busy: usize, changes: usize) -> String {
    match locale() {
        Locale::En if busy > 0 => format!(
            "Syncing changes with {provider}… {busy} item{} transferring",
            plural(busy)
        ),
        Locale::En if changes > 0 => format!("Syncing changes with {provider}… {changes} so far"),
        Locale::En => format!("Syncing changes with {provider}…"),
        Locale::ZhCn if busy > 0 => format!("正在与 {provider} 同步… 正在传输 {busy} 个项目"),
        Locale::ZhCn if changes > 0 => format!("正在与 {provider} 同步… 已同步 {changes} 处更改"),
        Locale::ZhCn => format!("正在与 {provider} 同步…"),
    }
}

// Use literal format strings so Rust checks the arguments of every translation.
macro_rules! messages {
    ($($name:ident($($arg:ident: $ty:ty),*) => $en:expr, $zh_cn:expr;)*) => {
        messages!(@impl $( $name($($arg: $ty),*) => $en, $zh_cn; )*);
    };
    (in $loc:ident; $($name:ident($($arg:ident: $ty:ty),*) => $en:expr, $zh_cn:expr;)*) => {
        messages!(@impl $( $name($loc: Locale, $($arg: $ty),*) using $loc => $en, $zh_cn; )*);
    };
    (@impl $($name:ident($($arg:ident: $ty:ty),*) $(using $loc:ident)? => $en:expr, $zh_cn:expr;)*) => {
        $(
            pub(crate) fn $name($($arg: $ty),*) -> String {
                match messages!(@locale $($loc)?) {
                    Locale::En => $en,
                    Locale::ZhCn => $zh_cn,
                }
            }
        )*
    };
    (@locale $loc:ident) => { $loc };
    (@locale) => { locale() };
}

messages! {
    fmt_cut_items(n: usize) =>
        format!("Cut {} — paste to move", fmt_items(n)), format!("已剪切 {}，粘贴即可移动", fmt_items(n));
    fmt_conflict_message(name: &str) =>
        format!("An item named “{name}” already exists in this folder."),
        format!("此文件夹中已存在名为“{name}”的项目。");
    fmt_conflict_progress(index: usize, total: usize) =>
        format!("{index} / {total}"), format!("{index} / {total}");
    fmt_cut_badge(n: usize) =>
        format!("✂ {} to move", fmt_items(n)), format!("✂ 待移动 {}", fmt_items(n));
    fmt_batch_rename_title(n: usize) =>
        format!("Rename {n} Item{}", plural(n)), format!("批量重命名 {n} 个项目");
    fmt_batch_preview_count(changed: usize, total: usize) =>
        format!("{changed} of {total} will be renamed"), format!("将重命名 {changed} 个项目，共 {total} 个");
    fmt_update_available(ver: &str, current: &str) =>
        format!("Folio {ver} is available (you have v{current})."),
        format!("Folio {ver} 已推出（当前版本为 v{current}）。");
    fmt_downloading_update(ver: &str) =>
        format!("Downloading Folio {ver}… the app will relaunch itself."),
        format!("正在下载 Folio {ver}… 完成后将自动重新启动。");
    fmt_update_failed(reason: &str) =>
        format!("Update failed: {reason}."), format!("更新失败：{reason}。");
    fmt_release_available(ver: &str) =>
        format!("{ver} is available."), format!("{ver} 已推出。");
    fmt_installing_update(ver: &str) =>
        format!("Installing {ver}… the app will relaunch."),
        format!("正在安装 {ver}… 完成后将重新启动。");
    fmt_version(version: &str, build: &str) =>
        format!("Version {version} ({build})"), format!("版本 {version}（{build}）");
    fmt_page_of(page: usize, total: usize) =>
        format!("{page} / {total}"), format!("第 {page} 页 / 共 {total} 页");
    fmt_filter_matches(matched: usize, total: usize) =>
        format!("{matched} of {total}"), format!("匹配 {matched} 项，共 {total} 项");
    fmt_folder_app_error(err: &str) =>
        format!("⚠ Couldn’t change the default folder app: {err}"),
        format!("⚠ 无法更改打开文件夹的默认应用：{err}");
    fmt_scripts_loaded(n: usize) =>
        format!("{n} script{} loaded — the README there explains the format.", plural(n)),
        format!("已载入 {n} 个脚本。有关脚本格式，请参阅文件夹中的 README。");
    fmt_builtin_shortcut(key: &str) =>
        format!("built-in {key}"), format!("内置快捷键 {key}");
    fmt_shortcut_conflict(names: &[String]) =>
        format!("Also used by {} — only one will run", names.join(list_separator())),
        format!("{} 也使用此快捷键，只会执行其中一项", names.join(list_separator()));
    fmt_shortcut_conflict_count(n: usize) =>
        format!("⚠ {n} shortcuts conflict — marked in red below. Rebind or clear one of each pair."),
        format!("⚠ 有 {n} 个快捷键冲突，已用红色标出。请更改或清除每组中冲突的快捷键。");
    fmt_current_icon_pack(path: &str) =>
        format!("Current pack: {path}"), format!("当前图标包：{path}");
    fmt_view_tooltip(view: &str) =>
        format!("View: {view}"), format!("显示方式：{view}");
    fmt_open_items(n: usize) =>
        format!("Open {n} Items"), format!("打开 {n} 个项目");
    fmt_quick_look_items(n: usize) =>
        format!("Quick Look {n} Items"), format!("快速查看 {n} 个项目");
    fmt_copy_items(n: usize) =>
        format!("Copy {n} Items"), format!("拷贝 {n} 个项目");
    fmt_duplicate_items(n: usize) =>
        format!("Duplicate {n} Items"), format!("为 {n} 个项目制作副本");
    fmt_compress_items(n: usize) =>
        format!("Compress {n} Items"), format!("压缩 {n} 个项目");
    fmt_symlinks(n: usize) =>
        format!("Make {n} Symlinks"), format!("创建 {n} 个符号链接");
    fmt_symlinks_other_pane(n: usize) =>
        format!("Make {n} Symlinks in Other Pane"), format!("在另一窗格创建 {n} 个符号链接");
    fmt_rename_items(n: usize) =>
        format!("Rename {n} Items…"), format!("批量重命名 {n} 个项目…");
    fmt_trash_items(n: usize) =>
        format!("Move {n} Items to Trash"), format!("将 {n} 个项目移到废纸篓");
    fmt_copy_to(where_: &str) =>
        format!("Copy to “{where_}”"), format!("拷贝到“{where_}”");
    fmt_move_to(where_: &str) =>
        format!("Move to “{where_}”"), format!("移到“{where_}”");
    fmt_sync_with(provider: &str) =>
        format!("Sync Now with {provider}"), format!("立即与 {provider} 同步");
    fmt_open_in(name: &str) =>
        format!("Open in {name}"), format!("在 {name} 中打开");
    fmt_delete_failed(n: usize) =>
        format!("Couldn't delete {}", fmt_items(n)), format!("无法删除 {}", fmt_items(n));
    fmt_copy_of(n: usize) =>
        format!("Copy of {}", fmt_items(n)), format!("拷贝 {}", fmt_items(n));
    fmt_move_of(n: usize) =>
        format!("Move of {}", fmt_items(n)), format!("移动 {}", fmt_items(n));
    fmt_rename_of(n: usize) =>
        format!("Rename of {}", fmt_items(n)), format!("重命名 {}", fmt_items(n));
    fmt_rename_of_name(name: &str) =>
        format!("Rename of “{name}”"), format!("重命名“{name}”");
    fmt_trash_of(n: usize) =>
        format!("Move to Trash of {}", fmt_items(n)), format!("将 {} 移到废纸篓", fmt_items(n));
    fmt_new_items(n: usize) =>
        format!("New {}", fmt_items(n)), format!("新建 {}", fmt_items(n));
    fmt_new_item_name(name: &str) =>
        format!("New “{name}”"), format!("新建“{name}”");
    fmt_exact_size(size: &str, bytes: &str) =>
        format!("{size} ({bytes} bytes)"), format!("{size}（{bytes} 字节）");
    fmt_size_on_disk(size: &str, n: usize) =>
        format!("{size} on disk · {}", fmt_items(n)), format!("占用磁盘 {size} · {}", fmt_items(n));
    fmt_renamed(n: usize) =>
        format!("Renamed {}", fmt_items(n)), format!("已重命名 {}", fmt_items(n));
    fmt_more(n: usize) =>
        format!("…and {n} more"), format!("…另有 {n} 项");
    fmt_progress(done: &str, total: &str) =>
        format!("{done} of {total}"), format!("{done} / {total}");
    fmt_duplicating(path: &str) =>
        format!("Duplicating {path}"), format!("正在为“{path}”制作副本");
    fmt_symlink_failed(name: &str, err: &str) =>
        format!("Couldn't create a symlink to “{name}”: {err}"),
        format!("无法创建指向“{name}”的符号链接：{err}");
    fmt_cloud_download_failed(name: &str, err: &str) =>
        format!("Couldn’t download “{name}”: {err}"), format!("无法下载“{name}”：{err}");
    fmt_cloud_download_failures(n: usize, name: &str, err: &str) =>
        format!("Couldn’t download {n} files (e.g. “{name}”: {err})"),
        format!("无法下载 {n} 个文件（例如“{name}”：{err}）");
    fmt_sync_failed(err: &str) =>
        format!("Sync failed: {err}"), format!("同步失败：{err}");
    fmt_sync_started(name: &str) =>
        format!("Started {name} — syncing changes…"), format!("已启动 {name}，正在同步更改…");
    fmt_sync_background(name: &str) =>
        format!("{name} is still syncing in the background — folder reloaded with what's arrived so far."),
        format!("{name} 仍在后台同步。文件夹已刷新并显示当前已收到的内容。");
    fmt_sync_up_to_date(name: &str) =>
        format!("Up to date with {name}."), format!("已与 {name} 同步。");
    fmt_sync_completed(name: &str, changes: usize) =>
        format!("Synced {changes} change{} from {name} — folder updated.", plural(changes)),
        format!("已从 {name} 同步 {changes} 处更改并更新文件夹。");
    fmt_eject(name: &str) =>
        format!("Eject “{name}”"), format!("推出“{name}”");
    fmt_ejecting(name: &str) =>
        format!("Ejecting “{name}”…"), format!("正在推出“{name}”…");
    fmt_ejected(name: &str) =>
        format!("Ejected “{name}”"), format!("已推出“{name}”");
    fmt_eject_failed(name: &str, err: &str) =>
        format!("Couldn’t eject “{name}”: {err}"), format!("无法推出“{name}”：{err}");
    fmt_terminal_missing_dir(path: &str) =>
        format!("cd: no such directory: {path}"), format!("cd: 没有此目录：{path}");
    fmt_terminal_error(err: &str) =>
        format!("error: {err}"), format!("错误：{err}");
    fmt_archive_preview(n: usize) =>
        format!("Archive · {}", fmt_items(n)), format!("归档文件 · {}", fmt_items(n));
    fmt_download_failed(err: &str) =>
        format!("Download failed: {err}"), format!("下载失败：{err}");
    fmt_default_app_refused(status: i32) =>
        format!("macOS refused the change (error {status})"), format!("macOS 拒绝了更改（错误 {status}）");
}

messages! {
    in loc;
    fmt_replace_rollback_failed(backup: &str, err: &std::io::Error) =>
        format!("Could not restore the existing item ({err}). It is saved at {backup}."),
        format!("无法还原现有项目（{err}）。项目已保存在 {backup}。");
}

pub(crate) fn fmt_reverting(undo: bool, label: &str) -> String {
    match (locale(), undo) {
        (Locale::En, true) => format!("Undoing {label}"),
        (Locale::En, false) => format!("Redoing {label}"),
        (Locale::ZhCn, true) => format!("正在撤销：{label}"),
        (Locale::ZhCn, false) => format!("正在重做：{label}"),
    }
}

pub(crate) fn fmt_reverted(undo: bool, label: &str, left: usize) -> String {
    match (locale(), undo, left) {
        (Locale::En, true, 0) => format!("Undid {label}"),
        (Locale::En, false, 0) => format!("Redid {label}"),
        (Locale::En, true, _) => format!(
            "Undid {label}; left {} changed since in place",
            fmt_items(left)
        ),
        (Locale::En, false, _) => format!(
            "Redid {label}; left {} changed since in place",
            fmt_items(left)
        ),
        (Locale::ZhCn, true, 0) => format!("已撤销：{label}"),
        (Locale::ZhCn, false, 0) => format!("已重做：{label}"),
        (Locale::ZhCn, true, _) => {
            format!("已撤销：{label}。{} 已更改，保留在原处", fmt_items(left))
        }
        (Locale::ZhCn, false, _) => {
            format!("已重做：{label}。{} 已更改，保留在原处", fmt_items(left))
        }
    }
}

pub(crate) enum RevertFailure {
    Changed,
    Moved,
    Other,
}

pub(crate) fn fmt_revert_failed(undo: bool, label: &str, failure: RevertFailure) -> String {
    let action = match (locale(), undo) {
        (Locale::En, true) => "undo",
        (Locale::En, false) => "redo",
        (Locale::ZhCn, true) => "撤销",
        (Locale::ZhCn, false) => "重做",
    };
    match (locale(), failure) {
        (Locale::En, RevertFailure::Changed) => {
            format!("Couldn't {action} {label} — changed since, so left in place")
        }
        (Locale::En, RevertFailure::Moved) => {
            format!("Couldn't {action} {label} — the items have moved since")
        }
        (Locale::En, RevertFailure::Other) => format!("Couldn't {action} {label}"),
        (Locale::ZhCn, RevertFailure::Changed) => {
            format!("无法{action}“{label}”：项目已更改，保留在原处")
        }
        (Locale::ZhCn, RevertFailure::Moved) => format!("无法{action}“{label}”：项目已移动"),
        (Locale::ZhCn, RevertFailure::Other) => format!("无法{action}“{label}”"),
    }
}

pub(crate) fn fmt_channels(value: &str) -> String {
    match value {
        "1" => s().mono.into(),
        "2" => s().stereo.into(),
        _ => match locale() {
            Locale::En => format!("{value} channels"),
            Locale::ZhCn => format!("{value} 声道"),
        },
    }
}

messages! {
    in loc;
    fmt_inspect_failed(name: &str, error: &std::io::Error) =>
        format!("Couldn't inspect “{name}”: {error}"), format!("无法检查“{name}”：{error}");
    fmt_remove_failed(name: &str, error: &std::io::Error) =>
        format!("Couldn't remove “{name}”: {error}"), format!("无法移除“{name}”：{error}");
    fmt_transfer_conflict(name: &str) =>
        format!("“{name}” already exists there"), format!("目标位置已存在“{name}”");
    fmt_copy_failed(name: &str) =>
        format!("Couldn't copy “{name}”"), format!("无法拷贝“{name}”");
    fmt_copy_to_disk_failed(name: &str, error: &std::io::Error) =>
        format!("Couldn't flush “{name}” to disk ({error}); kept the original"),
        format!("无法将“{name}”写入磁盘（{error}），原件已保留");
    fmt_cleanup_failed(name: &str, first: &str, errors: usize) =>
        format!("Move copied “{name}”, but source cleanup was incomplete: {first} ({errors} errors)"),
        format!("已拷贝“{name}”，但未能完全清理原件：{first}（{errors} 个错误）");
    fmt_move_source_changed(name: &str) =>
        format!("“{name}” changed during the move; kept the original"),
        format!("“{name}”在移动期间发生更改，原件已保留");
    fmt_additional_errors(first: &str, more: usize) =>
        format!("{first} (+{more} more)"), format!("{first}（另有 {more} 条）");
    fmt_restore_source_changed(name: &str) =>
        format!("“{name}” changed or couldn't be read; left in place"),
        format!("“{name}”已更改或无法读取，保留在原处");
    fmt_undo_trash_failed(name: &str) =>
        format!("Couldn't undo “{name}”: changed, missing, or couldn't move to Trash"),
        format!("无法撤销“{name}”：项目已更改、丢失或无法移到废纸篓");
}

pub(crate) fn fmt_file_placement_error(
    loc: Locale,
    moving: bool,
    name: &str,
    error: &std::io::Error,
) -> String {
    match (loc, moving) {
        (Locale::En, true) => format!("Couldn't move “{name}”: {error}"),
        (Locale::En, false) => format!("Couldn't copy “{name}”: {error}"),
        (Locale::ZhCn, true) => format!("无法移动“{name}”：{error}"),
        (Locale::ZhCn, false) => format!("无法拷贝“{name}”：{error}"),
    }
}
