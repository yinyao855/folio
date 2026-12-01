use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

use crate::app::file_ops::{plan_paste_items, rename_selection_end};
use crate::fs_listing::{
    AnchorFallback, fallback_anchor, fingerprint, folder_size_lookup, folder_size_store,
    FolderWatcher, FsBatch, info_cache_insert, invalidate_path_caches, Lru, NatKey,
    natural_compare, read_entries, read_entries_fast, sort_entries, validate_listing_caches,
};
use crate::fs_ops::{
    c_path, ConflictPolicy, copy_item, CopyCtx, JobProgress, keep_both_name, remove_staged,
    place, rename_excl, rename_no_clobber, reverse_steps, revert_renames, run_transfer, run_transfer_plan, STAGE_PREFIX,
    sweep_stale_partials, TEST_BEFORE_DELETE, TEST_FORCE_EXDEV, TEST_NO_CLONE, TEST_TRASH,
    transfer_undo_op, TransferItem, TransferKind, trash_unchanged, tree_stamp, UndoOp, zip_command,
};
use crate::keymap::{canon_keystroke, KeyAction, Keymap, pretty_keystroke};
use crate::macos::{app_icon_key, icon_key, run_with_deadline};
use crate::model::{
    Action, BatchMode, BatchRename, ClipboardMode, ColumnWidths, Entry, FileClipboard, group_digits, group_entries_by_kind, menu_layout,
    MENU_ROW_H, MenuNode, mode_string, path_label, RowRef, SortKey, Tab, ViewMode,
};
use crate::prefs::{
    Prefs, set_active_prefs, sort_key_from_name, sort_key_name, view_mode_from_key, view_mode_key,
};
use crate::preview::{
    build_preview_content, format_duration, gather_info, lookup_info, MdBlock, media_kind,
    pdf_meta, pdf_width_bucket, PreviewContent, ql_thumbnail, read_text_prefix,
    render_pdf_page_cg,
};
use crate::search::{command_matches, FileIndex, fold_query, Frecency, IndexEntry, MAX_FRECENCY_BIAS, TopK};
use crate::templates::{
    create_custom_file, create_file_from_bytes, create_file_from_user_template, unique_template_path,
    NewFileKind,
};
use crate::ui_widgets::{entry_opacity, is_hidden_name};

#[test]
fn space_toggles_inspector_and_preserves_enabled_sections() {
    for (preview, info) in [(true, true), (true, false), (false, true)] {
        let mut prefs = Prefs { preview, info, ..Prefs::default() };
        let mut closed = false;
        prefs.toggle_inspector(&mut closed);
        assert!(closed);
        assert_eq!((prefs.preview, prefs.info), (preview, info));
        prefs.toggle_inspector(&mut closed);
        assert!(!closed);
        assert_eq!((prefs.preview, prefs.info), (preview, info));
    }
}

#[test]
fn space_enables_preview_when_inspector_has_no_sections() {
    for mut closed in [false, true] {
        let mut prefs = Prefs { preview: false, info: false, ..Prefs::default() };
        prefs.toggle_inspector(&mut closed);
        assert!(!closed);
        assert!(prefs.preview);
        assert!(!prefs.info);
        prefs.toggle_inspector(&mut closed);
        assert!(closed && prefs.preview);
    }
}

#[test]
fn cmtime_matches_coremedia_layout_and_converts_numeric_times() {
    use crate::preview::CMTime;
    use objc2::Encode;
    use std::mem::{align_of, offset_of, size_of};

    assert_eq!(CMTime::ENCODING.to_string(), "{?=qiIq}");
    assert_eq!((size_of::<CMTime>(), align_of::<CMTime>()), (24, 4));
    assert_eq!([offset_of!(CMTime, value), offset_of!(CMTime, timescale),
        offset_of!(CMTime, flags), offset_of!(CMTime, epoch)], [0, 8, 12, 16]);

    let t = CMTime { value: 5, timescale: 2, flags: 1, epoch: 0 };
    assert_eq!(t.duration_secs(), Some(2.5));
    assert_eq!(CMTime { flags: 3, ..t }.seconds(), Some(2.5)); // valid and rounded
    assert_eq!(CMTime { value: 0, ..t }.duration_secs(), None);
    let negative = CMTime { value: -1, ..t };
    assert_eq!(negative.duration_secs(), None);
    assert_eq!(negative.position_secs(None), 0.0);
    assert_eq!(t.position_secs(Some(2.0)), 2.0);
    assert_eq!(t.position_secs(None), 2.5);
    for invalid in [
        CMTime { flags: 0, ..t }, CMTime { flags: 1 | 16, ..t },
        CMTime { flags: 1 | 4, ..t }, CMTime { flags: 1 | 8, ..t },
        CMTime { timescale: 0, ..t }, CMTime { timescale: -1, ..t },
    ] {
        assert_eq!(invalid.duration_secs(), None);
        assert_eq!(invalid.position_secs(Some(2.0)), 0.0);
    }
}

#[test]
fn seek_time_rounds_to_ticks_and_clamps_to_duration() {
    use crate::preview::CMTime;

    let seek = CMTime::seek_time(1.234, 8.5).unwrap();
    assert_eq!((seek.value, seek.timescale, seek.flags, seek.epoch), (740, 600, 1, 0));
    assert_eq!(CMTime::seek_time(-9.0, 8.5).unwrap().seconds(), Some(0.0));
    assert_eq!(CMTime::seek_time(9.0, 8.5).unwrap().seconds(), Some(8.5));
    assert!(CMTime::seek_time(9.0, 8.501).unwrap().seconds().unwrap() <= 8.501);
    for duration in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        assert!(CMTime::seek_time(1.0, duration).is_none());
    }
    assert!(CMTime::seek_time(f64::NAN, 8.5).is_none());
}

#[test]
fn media_scrub_targets_and_replay_threshold() {
    use crate::preview::MediaState;

    let empty = MediaState::default();
    assert_eq!(empty.scrub_target(0.5), None);
    assert!(!empty.near_end());
    let state = MediaState { duration_secs: Some(20.0), ..empty };
    for (ratio, seconds) in [(-0.5, 0.0), (0.0, 0.0), (0.4, 8.0), (1.0, 20.0), (1.25, 20.0)] {
        assert_eq!(state.scrub_target(ratio), Some(seconds));
    }
    assert_eq!(state.scrub_target(f64::NAN), None);
    for (seconds, replay) in [(0.0, false), (19.84, false), (19.85, true), (20.0, true)] {
        assert_eq!(MediaState { current_secs: seconds, ..state }.near_end(), replay);
    }
}

#[test]
fn native_video_frame_ignores_jitter_and_tracks_moves_and_resizes() {
    use crate::preview::media_frame_changed;
    use objc2_foundation::{NSPoint, NSRect, NSSize};

    let rect = |x, y, w, h| NSRect::new(NSPoint::new(x, y), NSSize::new(w, h));
    let frame = rect(20.0, 40.0, 300.0, 160.0);
    assert!(!media_frame_changed(frame, frame));
    assert!(!media_frame_changed(frame, rect(20.001, 39.999, 300.001, 159.999)));
    for changed in [
        rect(21.0, 40.0, 300.0, 160.0),
        rect(20.0, 39.0, 300.0, 160.0),
        rect(20.0, 40.0, 301.0, 160.0),
        rect(20.0, 40.0, 300.0, 159.0),
    ] {
        assert!(media_frame_changed(frame, changed));
    }
}

#[test]
fn hidden_entry_opacity_distinguishes_states() {
    assert!(is_hidden_name(".git"));
    assert!(is_hidden_name(".DS_Store"));
    assert!(!is_hidden_name(".."));
    assert!(!is_hidden_name("."));
    assert!(!is_hidden_name("README.md"));

    assert_eq!(entry_opacity("README.md", false, false), None);
    assert_eq!(entry_opacity("..", false, false), None);
    assert_eq!(entry_opacity(".env", false, false), Some(0.58));
    assert_eq!(entry_opacity("README.md", true, false), Some(0.45));
    assert_eq!(entry_opacity(".env", true, false), Some(0.38));
    assert_eq!(entry_opacity(".env", false, true), None);
}

#[test]
fn run_with_deadline_kills_a_stalled_child() {
    let mut slow = Command::new("/bin/sleep");
    slow.arg("30");
    let t = Instant::now();
    let r = run_with_deadline(slow, Duration::from_millis(300));
    assert!(r.unwrap_err().contains("timed out"));
    assert!(t.elapsed() < Duration::from_secs(5), "should not wait for the child");

    assert_eq!(run_with_deadline(Command::new("/usr/bin/true"), Duration::from_secs(5)), Ok(()));

    let mut bad = Command::new("/bin/sh");
    bad.args(["-c", "echo 'download: nope' >&2; exit 1"]);
    assert_eq!(run_with_deadline(bad, Duration::from_secs(5)), Err("download: nope".to_string()));
}

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("folio-test-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn app_icon_key_is_unique_per_bundle() {
    let safari = Path::new("/Applications/Safari.app");
    let preview = Path::new("/System/Applications/Preview.app");
    let other_safari = Path::new("/Users/test/Applications/Safari.app");

    let safari_key = app_icon_key(safari);
    assert_eq!(safari_key, "\u{0}app:/Applications/Safari.app");
    assert_ne!(safari_key, app_icon_key(preview));
    assert_ne!(safari_key, app_icon_key(other_safari));
    assert_ne!(safari_key, icon_key(safari).unwrap());
}

#[test]
fn builtin_ooxml_templates_are_valid_zip_packages() {
    let root = scratch("ooxml-templates");
    let packages: [(NewFileKind, &[&str]); 3] = [
        (NewFileKind::Docx, &["word/document.xml", "word/_rels/document.xml.rels"]),
        (NewFileKind::Xlsx, &[
            "xl/workbook.xml", "xl/_rels/workbook.xml.rels", "xl/worksheets/sheet1.xml", "xl/styles.xml",
        ]),
        (NewFileKind::Pptx, &[
            "ppt/presentation.xml", "ppt/_rels/presentation.xml.rels", "ppt/presProps.xml",
            "ppt/slides/slide1.xml", "ppt/slides/_rels/slide1.xml.rels",
            "ppt/slideLayouts/slideLayout1.xml", "ppt/slideLayouts/_rels/slideLayout1.xml.rels",
            "ppt/slideMasters/slideMaster1.xml", "ppt/slideMasters/_rels/slideMaster1.xml.rels",
            "ppt/theme/theme1.xml",
        ]),
    ];
    for (kind, parts) in packages {
        assert!(kind.bytes().starts_with(b"PK\x03\x04"));
        let path = root.join(format!("blank.{}", kind.ext()));
        fs::write(&path, kind.bytes()).unwrap();
        let test = Command::new("/usr/bin/unzip").arg("-t").arg(&path).output().unwrap();
        assert!(test.status.success(), "{kind:?}: {}", String::from_utf8_lossy(&test.stdout));
        let list = Command::new("/usr/bin/unzip").arg("-Z1").arg(&path).output().unwrap();
        assert!(list.status.success());
        let names = String::from_utf8(list.stdout).unwrap();
        for part in ["[Content_Types].xml", "_rels/.rels"].into_iter().chain(parts.iter().copied()) {
            assert!(names.lines().any(|name| name == part), "{kind:?} is missing {part}");
        }
    }
    assert!(NewFileKind::Txt.bytes().is_empty());
    assert!(NewFileKind::Md.bytes().is_empty());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn unique_template_path_increments_cleanly() {
    let dir = scratch("template-suffixes");
    assert_eq!(unique_template_path(&dir, "report.final", Some("docx")), dir.join("report.final.docx"));
    fs::write(dir.join("report.final.docx"), "keep").unwrap();
    std::os::unix::fs::symlink(dir.join("missing"), dir.join("report.final (2).docx")).unwrap();
    assert_eq!(unique_template_path(&dir, "report.final", Some("docx")), dir.join("report.final (3).docx"));
    fs::create_dir(dir.join("Makefile")).unwrap();
    assert_eq!(unique_template_path(&dir, "Makefile", None), dir.join("Makefile (2)"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn create_from_template_and_user_template() {
    let dir = scratch("create-templates");
    let kind = NewFileKind::Docx;
    let first = create_file_from_bytes(&dir, "Report", Some(kind.ext()), kind.bytes()).unwrap();
    assert_eq!(first, dir.join("Report.docx"));
    assert_eq!(fs::read(&first).unwrap(), kind.bytes());
    let copy = create_file_from_user_template(&dir, &first).unwrap();
    assert_eq!(copy, dir.join("Report (2).docx"));
    assert_eq!(fs::read(copy).unwrap(), kind.bytes());
    let source = dir.join("Makefile");
    fs::write(&source, b"user template").unwrap();
    let copy = create_file_from_user_template(&dir, &source).unwrap();
    assert_eq!(copy, dir.join("Makefile (2)"));
    assert_eq!(fs::read(copy).unwrap(), b"user template");

    let custom = create_custom_file(&dir, "notes.XLSX").unwrap();
    assert_eq!(custom, dir.join("notes.XLSX"));
    assert_eq!(fs::read(custom).unwrap(), NewFileKind::Xlsx.bytes());
    for name in ["main.rs", ".env", "keep spaces.txt "] {
        let custom = create_custom_file(&dir, name).unwrap();
        assert_eq!(custom, dir.join(name));
        assert_eq!(fs::metadata(custom).unwrap().len(), 0);
    }
    assert_eq!(create_custom_file(&dir, "Report.docx").unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&first).unwrap(), kind.bytes());
    for invalid in ["", ".", "..", "sub/name", "name:part", &"中".repeat(86)] {
        assert_eq!(create_custom_file(&dir, invalid).unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
    }

    let start = std::sync::Barrier::new(6);
    let paths: std::collections::HashSet<_> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..6).map(|n| {
            let (dir, start) = (&dir, &start);
            scope.spawn(move || {
                start.wait();
                let path = create_file_from_bytes(dir, "Concurrent", Some("txt"), &[n]).unwrap();
                assert_eq!(fs::read(&path).unwrap(), [n]);
                path
            })
        }).collect();
        workers.into_iter().map(|worker| worker.join().unwrap()).collect()
    });
    assert_eq!(paths.len(), 6);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn rename_selection_end_selects_stem_only() {
    for (name, is_dir, end) in [
        ("新建文本文档.txt", false, 6),
        ("report.final.docx", false, 12),
        (".env.local", false, 4),
        ("Makefile", false, 8),
        (".gitignore", false, 10),
        ("file.", false, 5),
        ("v1.0.release", true, 12),
        ("", false, 0),
    ] {
        assert_eq!(rename_selection_end(name, is_dir), end, "{name}");
    }
}

#[test]
fn command_palette_matches_new_file_commands() {
    for language in [crate::i18n::Language::En, crate::i18n::Language::ZhCn] {
        set_active_prefs(Prefs { language, ..Prefs::default() });
        assert!(matches!(command_matches("settings")[0].action, Action::OpenSettings));
        for query in ["new folder", "新建文件夹"] {
            assert!(matches!(command_matches(query)[0].action, Action::NewFolder), "{query}");
        }
        for query in ["new file", "new custom", "自定义文件"] {
            assert!(matches!(command_matches(query)[0].action, Action::NewCustomFile), "{query}");
        }
        for (kind, queries) in [
            (NewFileKind::Txt, ["new txt", "new text", "新建文本"]),
            (NewFileKind::Md, ["new md", "new markdown", "新建 markdown"]),
            (NewFileKind::Docx, ["new docx", "new word", "新建 word"]),
            (NewFileKind::Xlsx, ["new xlsx", "new excel", "新建 excel"]),
            (NewFileKind::Pptx, ["new pptx", "new ppt", "新建 ppt"]),
        ] {
            for query in queries {
                let items = command_matches(query);
                let first = &items[0];
                assert!(matches!(first.action, Action::NewFromTemplate(found) if found == kind), "{query}");
                assert!(first.title.contains(kind.label()));
                assert_eq!(first.subtitle, crate::i18n::s().new_template_description);
            }
        }
        for query in ["new doc", "docx", "nw docx"] {
            assert!(matches!(command_matches(query)[0].action, Action::NewFromTemplate(NewFileKind::Docx)), "{query}");
        }
    }
    set_active_prefs(Prefs::default());
}

#[test]
fn transfer_replace_file_and_dir_same_and_cross_volume() {
    let root = scratch("replace");
    let trash = root.join("trash");
    fs::create_dir(&trash).unwrap();
    TEST_TRASH.with(|slot| *slot.borrow_mut() = Some(trash.clone()));

    for (name, kind, force_exdev) in [
        ("rename", TransferKind::Move, false),
        ("cross-volume", TransferKind::Move, true),
        ("copy", TransferKind::Copy, false),
    ] {
        let src = root.join(name).join("src");
        let dest = root.join(name).join("dest");
        fs::create_dir_all(src.join("folder")).unwrap();
        fs::create_dir_all(dest.join("folder")).unwrap();
        fs::write(src.join("file"), "new file").unwrap();
        fs::write(src.join("folder/new"), "new folder").unwrap();
        fs::write(dest.join("file"), "old file").unwrap();
        fs::write(dest.join("folder/old"), "old folder").unwrap();
        let pairs = ["file", "folder"].map(|name| (src.join(name), dest.join(name)));

        TEST_FORCE_EXDEV.set(force_exdev);
        let out = run_transfer(&pairs, kind, ConflictPolicy::Replace, &JobProgress::default());
        TEST_FORCE_EXDEV.set(false);
        assert!(out.err.is_none(), "{name}: {:?}", out.err);
        assert_eq!(out.placed.len(), 2);
        assert_eq!(fs::read_to_string(dest.join("file")).unwrap(), "new file");
        assert_eq!(fs::read_to_string(dest.join("folder/new")).unwrap(), "new folder");
        assert!(!dest.join("folder/old").exists());
        assert_eq!(src.join("file").exists(), kind == TransferKind::Copy);
        assert_eq!(src.join("folder").exists(), kind == TransferKind::Copy);
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 2);
    }
    TEST_TRASH.with(|slot| *slot.borrow_mut() = None);
    let trashed: Vec<_> = fs::read_dir(&trash).unwrap().map(|entry| entry.unwrap().path()).collect();
    assert_eq!(trashed.iter().filter(|p| fs::read_to_string(p).is_ok_and(|s| s == "old file")).count(), 3);
    assert_eq!(trashed.iter().filter(|p| fs::read_to_string(p.join("old")).is_ok_and(|s| s == "old folder")).count(), 3);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn transfer_replace_rolls_back_if_source_missing() {
    let root = scratch("replace-rollback");
    let src = root.join("source");
    let dest = root.join("existing");
    fs::write(&src, "new").unwrap();
    fs::write(&dest, "original").unwrap();
    let mut attempts = 0;
    let err = place(&src, &dest, ConflictPolicy::Replace, crate::i18n::Locale::En, |target| {
        attempts += 1;
        if attempts == 2 {
            assert!(!dest.exists());
            fs::remove_file(&src).unwrap();
        }
        rename_excl(&src, target)
    }).unwrap_err();
    assert_eq!(attempts, 2);
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    assert_eq!(fs::read_to_string(&dest).unwrap(), "original");
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);

    let out = run_transfer(&[(src, dest.clone())], TransferKind::Move, ConflictPolicy::Replace, &JobProgress::default());
    assert!(out.placed.is_empty());
    assert!(out.err.is_some());
    assert_eq!(fs::read_to_string(&dest).unwrap(), "original");

    let src = root.join("another-source");
    fs::write(&src, "new").unwrap();
    let mut attempts = 0;
    let err = place(&src, &dest, ConflictPolicy::Replace, crate::i18n::Locale::En, |target| {
        attempts += 1;
        if attempts == 2 {
            fs::write(target, "racing item").unwrap();
        }
        rename_excl(&src, target)
    }).unwrap_err();
    let backup = fs::read_dir(&root).unwrap().map(|entry| entry.unwrap().path())
        .find(|path| path.file_name().unwrap().to_string_lossy().starts_with(".folio-replace-"))
        .unwrap();
    assert!(err.to_string().contains(backup.to_str().unwrap()));
    assert_eq!(fs::read_to_string(&backup).unwrap(), "original");
    assert_eq!(fs::read_to_string(&dest).unwrap(), "racing item");
    assert_eq!(fs::read_to_string(&src).unwrap(), "new");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn transfer_plan_mixed_policies() {
    let root = scratch("mixed-transfer-policies");
    let src = root.join("src");
    let dest = root.join("dest");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dest).unwrap();
    let items = [
        ("skip.txt", ConflictPolicy::Skip),
        ("keep.txt", ConflictPolicy::KeepBoth),
        ("replace.txt", ConflictPolicy::Replace),
    ].map(|(name, policy)| {
        let item = TransferItem { src: src.join(name), dest: dest.join(name), policy };
        fs::write(&item.src, "incoming").unwrap();
        fs::write(&item.dest, "existing").unwrap();
        item
    });
    let out = run_transfer_plan(&items, TransferKind::Copy, &JobProgress::default());
    assert!(out.err.is_some());
    assert_eq!(out.placed.into_iter().map(|p| p.dest).collect::<Vec<_>>(),
        [dest.join("keep 2.txt"), dest.join("replace.txt")]);
    assert_eq!(fs::read_to_string(dest.join("skip.txt")).unwrap(), "existing");
    assert_eq!(fs::read_to_string(dest.join("keep.txt")).unwrap(), "existing");
    assert_eq!(fs::read_to_string(dest.join("keep 2.txt")).unwrap(), "incoming");
    assert_eq!(fs::read_to_string(dest.join("replace.txt")).unwrap(), "incoming");
    assert!(items.iter().all(|item| item.src.exists()));
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 4);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn paste_plan_same_dir_and_conflicts() {
    let root = scratch("plan-paste");
    let dest = root.join("dest");
    let a = root.join("a");
    let b = root.join("b");
    for dir in [&dest, &a, &b] {
        fs::create_dir(dir).unwrap();
    }
    let same_dir = dest.join("same");
    let first = a.join("duplicate");
    let second = b.join("duplicate");
    let existing = a.join("existing");
    fs::write(&same_dir, "same folder").unwrap();
    fs::write(&first, "first").unwrap();
    fs::write(&second, "second").unwrap();
    fs::create_dir(&existing).unwrap();
    std::os::unix::fs::symlink("nowhere", dest.join("existing")).unwrap();

    let srcs = [dest.clone(), root.clone(), same_dir.clone(), first.clone(), second.clone(), existing.clone()];
    let plan = plan_paste_items(&srcs, &dest, TransferKind::Move);
    assert_eq!(plan.skipped_same_dir, 1);
    assert_eq!(plan.ready.len(), 1);
    assert_eq!(plan.ready[0].src, first);
    assert_eq!(plan.ready[0].policy, ConflictPolicy::Skip);
    assert_eq!(plan.conflicts.len(), 2);
    assert_eq!(plan.conflicts[0].src, second);
    assert_eq!(plan.conflicts[0].dest, dest.join("duplicate"));
    assert_eq!(plan.conflicts[0].src_size, Some(6));
    assert_eq!(plan.conflicts[0].dest_size, Some(5));
    assert!(plan.conflicts[0].src_modified.is_some());
    assert!(plan.conflicts[0].dest_modified.is_some());
    assert_eq!(plan.conflicts[1].src, existing);
    assert!(plan.conflicts[1].src_is_dir);
    assert!(!plan.conflicts[1].dest_is_dir);

    let exact = a.join("same 2");
    fs::write(&exact, "exact name").unwrap();
    let plan = plan_paste_items(&[same_dir.clone(), exact], &dest, TransferKind::Copy);
    assert_eq!(plan.skipped_same_dir, 0);
    assert!(plan.conflicts.is_empty());
    assert_eq!(plan.ready.len(), 2);
    assert_eq!(plan.ready[1].src, same_dir);
    assert_eq!(plan.ready[1].policy, ConflictPolicy::KeepBoth);
    let out = run_transfer_plan(&plan.ready, TransferKind::Copy, &JobProgress::default());
    assert!(out.err.is_none(), "{:?}", out.err);
    assert_eq!(out.placed[0].dest, dest.join("same 2"));
    assert_eq!(out.placed[1].dest, dest.join("same 3"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn clipboard_cut_state_and_cancel() {
    let first = PathBuf::from("/folder/first");
    let second = PathBuf::from("/folder/second");
    let paths = vec![first.clone(), second.clone()];
    let cut = FileClipboard::new(ClipboardMode::Cut, paths.clone(), 10);
    assert!(cut.is_cut_path(&first));
    assert!(cut.is_cut_path(&second));
    assert!(!cut.is_cut_path(Path::new("/folder")));
    assert_eq!(cut.paths, paths);
    assert!(cut.is_current_cut(10));
    assert!(!cut.is_current_cut(11));

    let mut clipboard = Some(cut.clone());
    assert!(FileClipboard::clear_cut(&mut clipboard));
    assert!(clipboard.is_none());
    assert!(!FileClipboard::clear_cut(&mut clipboard));

    let mut clipboard = Some(cut);
    assert!(clipboard.as_ref().unwrap().is_cut_path(&first));
    clipboard = Some(FileClipboard::new(ClipboardMode::Copy, paths, 11));
    assert!(!clipboard.as_ref().unwrap().is_cut_path(&first));
    assert!(!clipboard.as_ref().unwrap().is_current_cut(11));
    assert!(!FileClipboard::clear_cut(&mut clipboard));
    assert_eq!(clipboard.unwrap().mode, ClipboardMode::Copy);
}

fn entry(name: &str, is_dir: bool, size: u64, modified: Option<SystemTime>) -> Entry {
    Entry { name: name.into(), is_dir, size, modified, created: None, loaded: true, target: None }
}

fn names(entries: &[Entry]) -> Vec<&str> {
    entries.iter().map(|e| e.name.as_str()).collect()
}

fn nat_sorted(list: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = list.iter().map(|s| s.to_string()).collect();
    v.sort_by_cached_key(|n| NatKey::new(n));
    v
}

#[test]
fn compress_option_names_keeps_all_originals() {
    let d = scratch("zip-option-names");
    let names: Vec<String> = ["-m", "-T", "--", "ordinary.txt", "лапки\".txt"]
        .into_iter().map(String::from).collect();
    for name in &names { fs::write(d.join(name), name).unwrap(); }
    let archive = d.join("archive.zip");
    let status = zip_command(&d, &archive, &names).status().unwrap();
    assert!(status.success());
    let list = Command::new("unzip").args(["-Z1"]).arg(&archive).output().unwrap();
    let entries = String::from_utf8(list.stdout).unwrap();
    for name in &names {
        assert_eq!(fs::read_to_string(d.join(name)).unwrap(), *name);
        assert!(entries.lines().any(|line| line == name), "missing {name}");
    }
    fs::remove_dir_all(d).unwrap();
}

#[test]
fn copy_rejects_actual_descendant_and_accepts_external_symlink() {
    let d = scratch("copy-descendant");
    let src = d.join("src");
    let outside = d.join("outside");
    fs::create_dir_all(src.join("inside")).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(src.join("file"), "kept").unwrap();
    let alias = d.join("alias");
    let external = d.join("external");
    std::os::unix::fs::symlink(src.join("inside"), &alias).unwrap();
    std::os::unix::fs::symlink(&outside, &external).unwrap();
    // Check the engine boundary first with copying cancelled. On the old
    // implementation this fails safely, without entering recursive staging.
    let prog = JobProgress::default();
    prog.cancel.store(true, Ordering::Relaxed);
    let cx = CopyCtx { prog: &prog, clone: false, durable: false };
    assert_eq!(copy_item(&src, &alias.join("staged"), &cx, None).unwrap_err().kind(),
        std::io::ErrorKind::InvalidInput);
    TEST_NO_CLONE.set(true);
    for kind in [TransferKind::Copy, TransferKind::Move] {
        TEST_FORCE_EXDEV.set(true);
        let out = run_transfer(&[(src.clone(), alias.join("copy"))], kind,
            ConflictPolicy::Skip, &JobProgress::default());
        TEST_FORCE_EXDEV.set(false);
        assert!(out.placed.is_empty());
        assert!(out.err.as_deref().is_some_and(|e| e.contains("own descendant")));
        assert!(fs::read_dir(src.join("inside")).unwrap().next().is_none());
    }
    let out = run_transfer(&[(src.clone(), external.join("copy"))], TransferKind::Copy,
        ConflictPolicy::Skip, &JobProgress::default());
    TEST_NO_CLONE.set(false);
    assert!(out.err.is_none(), "{:?}", out.err);
    assert_eq!(fs::read_to_string(outside.join("copy/file")).unwrap(), "kept");
    // A source symlink itself is copied as a symlink, not walked.
    let out = run_transfer(&[(alias, outside.join("link"))], TransferKind::Copy,
        ConflictPolicy::Skip, &JobProgress::default());
    assert_eq!(out.placed.len(), 1);
    assert!(fs::symlink_metadata(outside.join("link")).unwrap().file_type().is_symlink());
    fs::remove_dir_all(d).unwrap();
}

#[test]
fn undo_detects_each_edited_entry_beside_future_mtime() {
    let d = scratch("undo-future-mtime");
    let copy = d.join("copy");
    fs::create_dir(&copy).unwrap();
    fs::write(copy.join("future"), "x").unwrap();
    fs::write(copy.join("edited"), "old").unwrap();
    let future = fs::File::open(copy.join("future")).unwrap();
    future.set_modified(SystemTime::now() + Duration::from_secs(86_400)).unwrap();
    let stamp = tree_stamp(&copy);
    std::thread::sleep(Duration::from_millis(10));
    fs::write(copy.join("edited"), "NEW").unwrap();
    let (trashed, changed) = trash_unchanged(vec![(copy.clone(), Some(stamp))]);
    assert!(trashed.is_empty());
    assert_eq!(changed, vec![copy.clone()]);
    assert_eq!(fs::read_to_string(copy.join("edited")).unwrap(), "NEW");
    fs::remove_dir_all(d).unwrap();
}

#[test]
fn cross_volume_move_reports_cleanup_permission_failure() {
    use std::os::unix::fs::PermissionsExt;
    let d = scratch("cleanup-permission");
    let src = d.join("src");
    let dst = d.join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(src.join("kept"), "original").unwrap();
    fs::set_permissions(&src, fs::Permissions::from_mode(0o555)).unwrap();
    TEST_FORCE_EXDEV.set(true);
    let out = run_transfer(&[(src.clone(), dst.join("copy"))], TransferKind::Move,
        ConflictPolicy::Skip, &JobProgress::default());
    TEST_FORCE_EXDEV.set(false);
    fs::set_permissions(&src, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(out.placed.len(), 1);
    assert!(src.join("kept").exists());
    assert!(out.err.is_some(), "cleanup failure must be visible");
    remove_staged(&d);
    assert!(!d.exists());
}

#[test]
fn unreadable_snapshot_never_authorizes_undo() {
    use std::os::unix::fs::PermissionsExt;
    let d = scratch("unreadable-stamp");
    let copy = d.join("copy");
    fs::create_dir(&copy).unwrap();
    fs::write(copy.join("file"), "data").unwrap();
    fs::set_permissions(&copy, fs::Permissions::from_mode(0o000)).unwrap();
    let stamp = tree_stamp(&copy);
    assert!(!stamp.complete);
    let (trashed, changed) = trash_unchanged(vec![(copy.clone(), Some(stamp))]);
    fs::set_permissions(&copy, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(trashed.is_empty());
    assert_eq!(changed, vec![copy.clone()]);
    assert_eq!(fs::read_to_string(copy.join("file")).unwrap(), "data");
    fs::remove_dir_all(d).unwrap();
}

#[test]
fn partial_move_undo_redo_preserves_retained_sources() {
    use std::os::unix::fs::PermissionsExt;
    let d = scratch("partial-undo");
    let src = d.join("src");
    let dest = d.join("dest");
    let trash = d.join("trash");
    fs::create_dir_all(src.join("locked")).unwrap();
    fs::create_dir(&trash).unwrap();
    fs::write(src.join("moved"), "moved data").unwrap();
    fs::write(src.join("locked/kept"), "retained data").unwrap();
    fs::set_permissions(src.join("locked"), fs::Permissions::from_mode(0o555)).unwrap();
    TEST_FORCE_EXDEV.set(true);
    let out = run_transfer(&[(src.clone(), dest.clone())], TransferKind::Move,
        ConflictPolicy::Skip, &JobProgress::default());
    TEST_FORCE_EXDEV.set(false);
    assert!(out.err.is_some());
    assert!(!src.join("moved").exists());
    assert!(src.join("locked/kept").exists());
    // A later edit to the retained source must survive undo and redo.
    fs::write(src.join("locked/kept"), "user edit").unwrap();
    let UndoOp::Steps(steps) = transfer_undo_op(TransferKind::Move, out.placed, false) else { panic!("partial move needs exact undo"); };
    TEST_TRASH.with(|t| *t.borrow_mut() = Some(trash));
    let (redo, err) = reverse_steps(steps, &JobProgress::default());
    assert!(err.is_none(), "{err:?}");
    assert!(!dest.exists());
    assert_eq!(fs::read_to_string(src.join("moved")).unwrap(), "moved data");
    assert_eq!(fs::read_to_string(src.join("locked/kept")).unwrap(), "user edit");
    let (undo, err) = reverse_steps(redo, &JobProgress::default());
    assert!(err.is_none(), "{err:?}");
    assert!(dest.join("moved").exists());
    assert!(!src.join("moved").exists());
    assert_eq!(fs::read_to_string(src.join("locked/kept")).unwrap(), "user edit");
    let (_, err) = reverse_steps(undo, &JobProgress::default());
    assert!(err.is_none(), "{err:?}");
    assert!(!dest.exists());
    TEST_TRASH.with(|t| *t.borrow_mut() = None);
    fs::set_permissions(src.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
    remove_staged(&d);
    assert!(!d.exists());
}

#[test]
fn partial_move_undo_keeps_complete_copy_when_restore_is_blocked() {
    let d = scratch("partial-undo-conflict");
    let src = d.join("src");
    let dest = d.join("dest");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("removed"), "original").unwrap();
    fs::write(src.join("retained"), "old").unwrap();
    let retained = src.join("retained");
    TEST_BEFORE_DELETE.with(|h| *h.borrow_mut() = Some(Box::new(move || {
        fs::write(&retained, "changed during copy").unwrap();
    })));
    TEST_FORCE_EXDEV.set(true);
    let out = run_transfer(&[(src.clone(), dest.clone())], TransferKind::Move,
        ConflictPolicy::Skip, &JobProgress::default());
    TEST_FORCE_EXDEV.set(false);
    TEST_BEFORE_DELETE.with(|h| *h.borrow_mut() = None);
    assert!(out.err.is_some());
    fs::write(src.join("removed"), "newcomer").unwrap();
    let UndoOp::Steps(steps) = transfer_undo_op(TransferKind::Move, out.placed, false) else { panic!(); };
    let (inverse, err) = reverse_steps(steps, &JobProgress::default());
    assert!(err.is_some());
    assert!(inverse.is_empty());
    assert_eq!(fs::read_to_string(src.join("removed")).unwrap(), "newcomer");
    assert_eq!(fs::read_to_string(dest.join("removed")).unwrap(), "original");
    fs::remove_dir_all(d).unwrap();
}

#[test]
fn read_only_folders_copy_move_and_rename() {
    use std::os::unix::fs::PermissionsExt;
    let d = scratch("ro-folder");
    let ro = d.join("ro");
    fs::create_dir(&ro).unwrap();
    fs::write(ro.join("f"), "x").unwrap();
    fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    // Copy (walked, as across volumes) keeps the read-only mode.
    TEST_NO_CLONE.set(true);
    let out = run_transfer(&[(ro.clone(), d.join("copy"))], TransferKind::Copy, ConflictPolicy::Skip, &JobProgress::default());
    TEST_NO_CLONE.set(false);
    assert!(out.err.is_none(), "{:?}", out.err);
    assert_eq!(mode(&d.join("copy")), 0o555);
    // Cloned copy too.
    let out = run_transfer(&[(ro.clone(), d.join("clone"))], TransferKind::Copy, ConflictPolicy::Skip, &JobProgress::default());
    assert!(out.err.is_none(), "{:?}", out.err);
    assert_eq!(mode(&d.join("clone")), 0o555);
    // Rename and move keep it as well.
    rename_excl(&ro, &d.join("renamed")).unwrap();
    assert_eq!(mode(&d.join("renamed")), 0o555);
    fs::create_dir(d.join("sub")).unwrap();
    rename_excl(&d.join("renamed"), &d.join("sub/moved")).unwrap();
    assert_eq!(mode(&d.join("sub/moved")), 0o555);
    remove_staged(&d);
}

#[test]
fn natural_sort_numbers_case_and_unicode() {
    // Digit runs compare numerically, not lexically.
    assert_eq!(nat_sorted(&["file10", "file2", "file1"]), ["file1", "file2", "file10"]);
    assert_eq!(nat_sorted(&["v1.10", "v1.9", "v1.2"]), ["v1.2", "v1.9", "v1.10"]);
    // Equal numbers: leading zeros only break the tie, deterministically.
    assert_eq!(nat_sorted(&["a1", "a01", "a001"]), ["a001", "a01", "a1"]);
    assert_eq!(nat_sorted(&["a01c", "a1b"]), ["a1b", "a01c"]);
    // Case-insensitive, with the raw name settling exact folds.
    assert_eq!(nat_sorted(&["banana", "Apple", "cherry"]), ["Apple", "banana", "cherry"]);
    assert_eq!(nat_sorted(&["readme", "README", "Readme"]), ["README", "Readme", "readme"]);
    // Non-ASCII names fold case too (Ö/ö sort together), numbers included.
    assert_eq!(nat_sorted(&["öl10", "Öl2", "ÖL1"]), ["ÖL1", "Öl2", "öl10"]);
    assert_eq!(nat_sorted(&["Ärger", "zebra", "ärger"]), ["zebra", "Ärger", "ärger"]);
    // Huge digit runs don't overflow.
    assert_eq!(
        nat_sorted(&["x99999999999999999999999", "x100000000000000000000000"]),
        ["x99999999999999999999999", "x100000000000000000000000"]
    );
    assert_eq!(natural_compare(b"abc", b"abc"), std::cmp::Ordering::Equal);
    assert_eq!(natural_compare(b"ab", b"abc"), std::cmp::Ordering::Less);
}

#[test]
fn group_by_kind_row_mapping() {
    let t = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1000));
    let mut v = vec![
        entry("b.pdf", false, 1, t),
        entry("a.png", false, 1, t),
        entry("dir", true, 0, t),
        entry("a.pdf", false, 1, t),
    ];
    sort_entries(&mut v, SortKey::Name, true, true);
    let marks = group_entries_by_kind(&mut v, false, true);
    // Broad categories in a fixed order: Folders, Images, PDF.
    assert_eq!(marks.iter().map(|m| m.1.as_str()).collect::<Vec<_>>(), ["Folders", "Images", "PDF"]);
    assert_eq!(marks.iter().map(|m| m.2).collect::<Vec<_>>(), [1, 1, 2]);
    let n: Vec<&str> = v.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(n, ["dir", "a.png", "a.pdf", "b.pdf"]);
    let mut tab = Tab::new(PathBuf::from("/"));
    tab.entries = v;
    set_active_prefs(Prefs { group_by_kind: true, ..Prefs::default() });
    tab.group_marks = marks;
    assert!(tab.grouped());
    assert_eq!(tab.rows_len(), 9);
    let refs: Vec<_> = (0..9).map(|r| tab.row_ref(r).unwrap()).collect();
    assert_eq!(
        refs,
        [
            RowRef::Header(0), RowRef::Entry(0),
            RowRef::Spacer, RowRef::Header(1), RowRef::Entry(1),
            RowRef::Spacer, RowRef::Header(2), RowRef::Entry(2), RowRef::Entry(3),
        ]
    );
    assert!(tab.row_ref(9).is_none());
    for e in 0..4 {
        assert_eq!(tab.row_ref(tab.entry_row(e)), Some(RowRef::Entry(e)));
    }
    tab.sort_key = SortKey::Kind;
    tab.sort_asc = false;
    tab.resort();
    assert_eq!(tab.group_marks[0].1, "Folders");
}

#[test]
fn sort_ties_break_by_natural_name_deterministically() {
    let t = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1000));
    let later = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(2000));
    let base = vec![
        entry("file10", false, 5, t),
        entry("File2", false, 5, t),
        entry("dir", true, 0, later),
        entry("file1", false, 9, t),
    ];
    // Any input order gives the same output, for every key and direction.
    for key in [SortKey::None, SortKey::Name, SortKey::Kind, SortKey::Modified, SortKey::Size] {
        for asc in [true, false] {
            let mut a = base.clone();
            let mut b: Vec<Entry> = base.iter().rev().cloned().collect();
            sort_entries(&mut a, key, asc, false);
            sort_entries(&mut b, key, asc, false);
            assert_eq!(names(&a), names(&b), "{:?} asc={asc}", key.label());
        }
    }
    let mut v = base.clone();
    sort_entries(&mut v, SortKey::None, true, false);
    assert_eq!(names(&v), ["dir", "file1", "File2", "file10"]);
    // Equal sizes keep natural A→Z even when sorting descending.
    sort_entries(&mut v, SortKey::Size, false, false);
    assert_eq!(names(&v), ["file1", "File2", "file10", "dir"]);
    sort_entries(&mut v, SortKey::Modified, false, false);
    assert_eq!(names(&v), ["dir", "file1", "File2", "file10"]);
    sort_entries(&mut v, SortKey::Name, false, false);
    assert_eq!(names(&v), ["file10", "File2", "file1", "dir"]);
}

#[test]
fn sort_folders_first_across_all_keys_and_directions() {
    let early = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1000));
    let late = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(2000));
    let mut base = [
        entry("a10.txt", false, 10, late),
        entry("z10", true, 2, early),
        entry("a2.pdf", false, 8, early),
        entry("z2", true, 4, late),
    ];
    for e in &mut base {
        e.created = e.modified;
    }
    for (key, ascending, descending) in [
        (SortKey::None, ["z2", "z10", "a2.pdf", "a10.txt"], ["z2", "z10", "a2.pdf", "a10.txt"]),
        (SortKey::Name, ["z2", "z10", "a2.pdf", "a10.txt"], ["z10", "z2", "a10.txt", "a2.pdf"]),
        (SortKey::Kind, ["z2", "z10", "a2.pdf", "a10.txt"], ["z2", "z10", "a10.txt", "a2.pdf"]),
        (SortKey::Modified, ["z10", "z2", "a2.pdf", "a10.txt"], ["z2", "z10", "a10.txt", "a2.pdf"]),
        (SortKey::Created, ["z10", "z2", "a2.pdf", "a10.txt"], ["z2", "z10", "a10.txt", "a2.pdf"]),
        (SortKey::Size, ["z10", "z2", "a2.pdf", "a10.txt"], ["z2", "z10", "a10.txt", "a2.pdf"]),
    ] {
        for (asc, expected) in [(true, ascending), (false, descending)] {
            let mut entries = base.clone();
            sort_entries(&mut entries, key, asc, true);
            assert_eq!(names(&entries), expected, "{} asc={asc}", key.label());
        }
    }

    let mut entries = base;
    for asc in [true, false] {
        sort_entries(&mut entries, SortKey::None, asc, false);
        assert_eq!(names(&entries), ["a2.pdf", "a10.txt", "z2", "z10"]);
    }
    sort_entries(&mut entries, SortKey::Size, false, false);
    assert_eq!(names(&entries), ["a10.txt", "a2.pdf", "z2", "z10"]);
}

#[test]
fn folders_first_defaults_to_true() {
    assert!(Prefs::default().folders_first);
}

#[test]
fn parallel_read_entries_matches_disk() {
    let d = scratch("par-read");
    for i in 0..300 {
        fs::write(d.join(format!("f{i}.txt")), vec![b'x'; i]).unwrap();
    }
    fs::create_dir(d.join("sub")).unwrap();
    let full = read_entries(&d);
    assert_eq!(full.len(), 301);
    assert!(full.iter().all(|e| e.loaded));
    // Folders first, then natural order.
    assert_eq!(full[0].name, "sub");
    assert!(full[0].is_dir);
    assert_eq!(names(&full[1..4]), ["f0.txt", "f1.txt", "f2.txt"]);
    assert_eq!(full[300].name, "f299.txt");
    for e in &full[1..] {
        let i: u64 = e.name[1..e.name.len() - 4].parse().unwrap();
        assert_eq!(e.size, i, "{}", e.name);
        assert!(e.modified.is_some());
    }
    // Same names and order as the cheap pass.
    assert_eq!(names(&full), names(&read_entries_fast(&d)));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn caches_invalidate_on_fingerprint_change() {
    let d = scratch("cache-fp");
    let sub = d.join("sub");
    let file = d.join("a.txt");
    fs::create_dir(&sub).unwrap();
    fs::write(&file, "one").unwrap();
    let sub_mtime = fs::metadata(&sub).unwrap().modified().ok();
    folder_size_store(sub.clone(), sub_mtime, 42);
    info_cache_insert(file.clone(), gather_info(&file), fingerprint(&file));
    // Unchanged listing: both survive.
    validate_listing_caches(&d, &read_entries(&d));
    assert_eq!(folder_size_lookup(&sub), Some(42));
    assert!(lookup_info(&file).is_some());
    // A child added to `sub` bumps its mtime; the file grows in place.
    std::thread::sleep(Duration::from_millis(20));
    fs::write(sub.join("new"), "x").unwrap();
    fs::write(&file, "longer").unwrap();
    validate_listing_caches(&d, &read_entries(&d));
    assert_eq!(folder_size_lookup(&sub), None);
    assert!(lookup_info(&file).is_none());
    // Watcher-path invalidation drops every ancestor's total.
    folder_size_store(d.clone(), None, 7);
    folder_size_store(sub.clone(), None, 7);
    invalidate_path_caches(&sub.join("new"));
    assert_eq!((folder_size_lookup(&d), folder_size_lookup(&sub)), (None, None));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn lru_evicts_least_recently_used() {
    let mut c: Lru<u32, u32> = Lru::new(8);
    for i in 0..8 {
        c.insert(i, i);
    }
    // Touch 0 so it's the most recent; inserting past the cap evicts the
    // oldest quarter (1 and 2), not 0.
    assert_eq!(c.get(&0), Some(&0));
    c.insert(100, 100);
    assert!(c.len() <= 8);
    assert_eq!(c.get(&0), Some(&0));
    assert_eq!(c.get(&1), None);
    assert_eq!(c.get(&100), Some(&100));
}

#[test]
fn anchor_falls_back_to_previous_row() {
    let old: Vec<PathBuf> = ["a", "b", "c", "d"].into_iter().map(PathBuf::from).collect();
    let alive = |keep: &'static [&'static str]| move |path: &Path| keep.iter().any(|n| path == Path::new(n));
    assert_eq!(fallback_anchor(&old, Path::new("c"), alive(&["a", "b", "c", "d"])), AnchorFallback::Keep);
    // "c" deleted → the row above it.
    assert_eq!(fallback_anchor(&old, Path::new("c"), alive(&["a", "b", "d"])), AnchorFallback::Move(1));
    // "b" and "c" deleted → still walks up past the gap.
    assert_eq!(fallback_anchor(&old, Path::new("c"), alive(&["a", "d"])), AnchorFallback::Move(0));
    // Nothing above survives → the next row below.
    assert_eq!(fallback_anchor(&old, Path::new("a"), alive(&["c", "d"])), AnchorFallback::Move(2));
    assert_eq!(fallback_anchor(&old, Path::new("b"), alive(&[])), AnchorFallback::Clear);
    // An anchor the old listing never had (e.g. just created) is left be.
    assert_eq!(fallback_anchor(&old, Path::new("zz"), alive(&["a"])), AnchorFallback::Keep);
}

#[test]
fn watcher_reports_new_and_growing_files() {
    let d = scratch("watch");
    let (tx, mut rx) = futures::channel::mpsc::unbounded();
    let w = FolderWatcher::spawn(tx).expect("watcher");
    w.set(vec![d.clone()]);
    // Wait until the thread has the folder watched.
    let t0 = Instant::now();
    while !w.covered.lock().unwrap().contains(&d) {
        assert!(t0.elapsed() < Duration::from_secs(2), "watch never registered");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(200));
    let next_batch = |rx: &mut futures::channel::mpsc::UnboundedReceiver<FsBatch>| {
        let t0 = Instant::now();
        loop {
            if let Ok(b) = rx.try_recv() {
                return Some(b);
            }
            if t0.elapsed() > Duration::from_secs(2) {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let f = d.join("download.part");
    fs::write(&f, "abc").unwrap();
    let b = next_batch(&mut rx).expect("no event for a new file within 2 s");
    assert!(b.dirs.contains(&d), "{b:?}");
    // Drain, then an in-place append (a growing download) reports too.
    std::thread::sleep(Duration::from_millis(300));
    while rx.try_recv().is_ok() {}
    {
        use std::io::Write;
        let mut h = fs::OpenOptions::new().append(true).open(&f).unwrap();
        h.write_all(b"more bytes").unwrap();
    }
    let b = next_batch(&mut rx).expect("no event for an in-place write within 2 s");
    assert!(b.dirs.contains(&d), "{b:?}");
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn fit_fills_wide_panes_with_name() {
    let w = ColumnWidths::default().fit(1200.0);
    assert_eq!((w.kind, w.date, w.size), (165.0, 185.0, 90.0));
    assert_eq!(w.name, 1200.0 - 440.0);
}

#[test]
fn fit_shrinks_then_scrolls_never_hides() {
    // Squeezed but everything still fits above minimums.
    let w = ColumnWidths::default().fit(560.0);
    assert!(w.kind > 0.0 && w.date > 0.0 && w.size > 0.0);
    assert!((w.name + w.kind + w.date + w.size - 560.0).abs() < 0.01);
    assert!(w.name >= 180.0 - 0.01);
    // Narrower than the minimums: every column stays, at its minimum,
    // and the total overflows the pane (horizontal scroll).
    let w = ColumnWidths::default().fit(260.0);
    assert_eq!((w.name, w.kind, w.date, w.size), (180.0, 70.0, 110.0, 60.0));
    assert!(w.name + w.kind + w.date + w.size > 260.0);
    // Unmeasured pane: preferences untouched.
    assert_eq!(ColumnWidths::default().fit(0.0).name, 320.0);
}

#[test]
fn batch_plan_modes_and_conflicts() {
    let d = scratch("batch");
    let a = d.join("IMG_001.jpg");
    let b = d.join("IMG_002.jpg");
    fs::write(&a, "a").unwrap();
    fs::write(&b, "b").unwrap();
    fs::write(d.join("taken.jpg"), "x").unwrap();
    let mut br = BatchRename {
        pane: 0,
        targets: vec![a.clone(), b.clone()],
        mode: BatchMode::Replace,
        a: "IMG_".into(),
        b: "Trip ".into(),
        field: 0,
        after: true,
    };
    let names: Vec<String> = br.plan().iter().map(|(_, t, _)| path_label(t)).collect();
    assert_eq!(names, ["Trip 001.jpg", "Trip 002.jpg"]);

    br.mode = BatchMode::Number;
    br.a = "Beach".into();
    br.b = "7".into();
    let names: Vec<String> = br.plan().iter().map(|(_, t, _)| path_label(t)).collect();
    assert_eq!(names, ["Beach 7.jpg", "Beach 8.jpg"]);

    br.mode = BatchMode::Add;
    br.a = "-v2".into();
    let names: Vec<String> = br.plan().iter().map(|(_, t, _)| path_label(t)).collect();
    assert_eq!(names, ["IMG_001-v2.jpg", "IMG_002-v2.jpg"]);

    // Everything → the same name, or onto an existing file: blocked.
    br.mode = BatchMode::Replace;
    br.a = "IMG_00".into();
    br.b = "".into();
    br.targets = vec![a.clone()];
    br.a = "IMG_001".into();
    br.b = "taken".into();
    assert!(br.plan()[0].2.is_some());
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn transfer_copy_move_and_no_clobber() {
    let d = scratch("xfer");
    let src = d.join("src");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("sub/f.txt"), "hello").unwrap();
    std::os::unix::fs::symlink("sub/f.txt", src.join("link")).unwrap();
    let dst = d.join("dst");
    fs::create_dir(&dst).unwrap();
    let skip = ConflictPolicy::Skip;

    let prog = JobProgress::default();
    let out = run_transfer(&[(src.clone(), dst.join("copy"))], TransferKind::Copy, skip, &prog);
    assert!(out.err.is_none(), "{:?}", out.err);
    assert_eq!(out.placed.len(), 1);
    assert_eq!(fs::read_to_string(dst.join("copy/sub/f.txt")).unwrap(), "hello");
    assert!(fs::symlink_metadata(dst.join("copy/link")).unwrap().file_type().is_symlink());
    assert_eq!(prog.done.load(Ordering::Relaxed), 5);

    // Destination exists → skipped, nothing overwritten.
    let out = run_transfer(&[(src.clone(), dst.join("copy"))], TransferKind::Copy, skip, &prog);
    assert!(out.placed.is_empty() && out.err.is_some());

    // Same-volume move is a rename.
    let out = run_transfer(&[(src.clone(), dst.join("moved"))], TransferKind::Move, skip, &prog);
    assert_eq!(out.placed.len(), 1);
    assert!(!src.exists() && dst.join("moved/sub/f.txt").exists());

    // Cancelled before starting: nothing copied, no partial left behind.
    let cancelled = JobProgress::default();
    cancelled.cancel.store(true, Ordering::Relaxed);
    let out = run_transfer(&[(dst.join("moved"), dst.join("c2"))], TransferKind::Copy, skip, &cancelled);
    assert!(out.placed.is_empty() && !dst.join("c2").exists());
    assert!(partials(&dst).is_empty());
    let _ = fs::remove_dir_all(&d);
}

/// Leftover `.folio-partial-*` names in `dir`.
fn partials(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(STAGE_PREFIX))
        .collect()
}

#[test]
fn racing_transfers_never_clobber() {
    let d = scratch("race");
    let dst = d.join("dst");
    fs::create_dir(&dst).unwrap();
    let srcs: Vec<PathBuf> = (0..8)
        .map(|i| {
            let p = d.join(format!("s{i}"));
            fs::create_dir(&p).unwrap();
            fs::write(p.join("t.txt"), format!("writer {i}")).unwrap();
            p.join("t.txt")
        })
        .collect();
    let race = |kind: TransferKind, policy: ConflictPolicy| -> usize {
        let gate = std::sync::Barrier::new(srcs.len());
        std::thread::scope(|s| {
            let hs: Vec<_> = srcs
                .iter()
                .map(|src| {
                    let (gate, dest) = (&gate, dst.join("t.txt"));
                    s.spawn(move || {
                        gate.wait();
                        run_transfer(&[(src.clone(), dest)], kind, policy, &JobProgress::default()).placed.len()
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).sum()
        })
    };
    // Eight copies race for one name: exactly one wins, intact.
    assert_eq!(race(TransferKind::Copy, ConflictPolicy::Skip), 1);
    assert!(fs::read_to_string(dst.join("t.txt")).unwrap().starts_with("writer "));
    assert!(partials(&dst).is_empty());
    // Moves onto the now-taken name all fail and keep their sources.
    assert_eq!(race(TransferKind::Move, ConflictPolicy::Skip), 0);
    assert!(srcs.iter().all(|s| s.exists()));
    // Keep Both: everyone lands, each under its own name.
    fs::remove_file(dst.join("t.txt")).unwrap();
    assert_eq!(race(TransferKind::Copy, ConflictPolicy::KeepBoth), 8);
    let mut names: Vec<String> =
        fs::read_dir(&dst).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    let mut want: Vec<String> = std::iter::once("t.txt".to_string()).chain((2..=8).map(|n| format!("t {n}.txt"))).collect();
    want.sort();
    assert_eq!(names, want);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn failed_copy_never_appears_under_final_name() {
    use std::os::unix::fs::PermissionsExt;
    let d = scratch("staged");
    let src = d.join("src");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("a.txt"), "a").unwrap();
    fs::write(src.join("sub/locked.txt"), "secret").unwrap();
    fs::set_permissions(src.join("sub/locked.txt"), fs::Permissions::from_mode(0o000)).unwrap();
    let dst = d.join("dst");
    fs::create_dir(&dst).unwrap();
    TEST_NO_CLONE.set(true);
    let out = run_transfer(&[(src.clone(), dst.join("src"))], TransferKind::Copy, ConflictPolicy::Skip, &JobProgress::default());
    TEST_NO_CLONE.set(false);
    fs::set_permissions(src.join("sub/locked.txt"), fs::Permissions::from_mode(0o644)).unwrap();
    assert!(out.placed.is_empty() && out.err.is_some());
    assert!(!dst.join("src").exists());
    assert!(partials(&dst).is_empty());
    // A dead process's partial is only swept once it's a day old.
    let stale = dst.join(format!("{STAGE_PREFIX}999999-0-x"));
    fs::create_dir(&stale).unwrap();
    sweep_stale_partials(&dst);
    assert!(stale.exists(), "too fresh to sweep");
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn cancel_stops_mid_file() {
    let d = scratch("cancel");
    let big = d.join("big.bin");
    let size = 512u64 << 20;
    {
        let f = fs::File::create(&big).unwrap();
        f.set_len(size).unwrap();
    }
    let dst = d.join("dst");
    fs::create_dir(&dst).unwrap();
    let prog = JobProgress::default();
    TEST_NO_CLONE.set(true);
    let started = Instant::now();
    let out = std::thread::scope(|s| {
        s.spawn(|| {
            // Cancel as soon as the copy is visibly under way.
            while prog.done.load(Ordering::Relaxed) == 0 && started.elapsed() < Duration::from_secs(10) {
                std::thread::yield_now();
            }
            prog.cancel.store(true, Ordering::Relaxed);
        });
        run_transfer(&[(big.clone(), dst.join("big.bin"))], TransferKind::Copy, ConflictPolicy::Skip, &prog)
    });
    TEST_NO_CLONE.set(false);
    let done = prog.done.load(Ordering::Relaxed);
    assert!(out.placed.is_empty());
    assert!(done > 0 && done < size, "progress inside the file, stopped early: {done}");
    assert!(!dst.join("big.bin").exists());
    assert!(partials(&dst).is_empty());
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn cross_volume_move_keeps_changed_sources() {
    let d = scratch("xvol");
    let make = |root: &Path| {
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("a.txt"), "aaa").unwrap();
        fs::write(root.join("b.txt"), "bbb").unwrap();
        fs::write(root.join("sub/c.txt"), "ccc").unwrap();
    };
    let dst = d.join("dst");
    fs::create_dir(&dst).unwrap();
    TEST_FORCE_EXDEV.set(true);

    // Clean copy + delete: everything arrives, the source is gone.
    let clean = d.join("clean");
    make(&clean);
    let out = run_transfer(&[(clean.clone(), dst.join("clean"))], TransferKind::Move, ConflictPolicy::Skip, &JobProgress::default());
    assert!(out.err.is_none(), "{:?}", out.err);
    assert!(!clean.exists());
    assert_eq!(fs::read_to_string(dst.join("clean/sub/c.txt")).unwrap(), "ccc");

    // A source edited mid-move is kept (and so is its folder).
    let src = d.join("src");
    make(&src);
    let a = src.join("a.txt");
    TEST_BEFORE_DELETE.with(|h| {
        *h.borrow_mut() = Some(Box::new(move || {
            std::thread::sleep(Duration::from_millis(5));
            fs::write(&a, "edited during the move").unwrap();
        }))
    });
    let out = run_transfer(&[(src.clone(), dst.join("src"))], TransferKind::Move, ConflictPolicy::Skip, &JobProgress::default());
    TEST_BEFORE_DELETE.with(|h| *h.borrow_mut() = None);
    TEST_FORCE_EXDEV.set(false);
    assert_eq!(out.placed.len(), 1);
    assert!(out.err.as_deref().is_some_and(|e| e.contains("changed during the move")), "{:?}", out.err);
    assert_eq!(fs::read_to_string(dst.join("src/a.txt")).unwrap(), "aaa");
    assert_eq!(fs::read_to_string(dst.join("src/sub/c.txt")).unwrap(), "ccc");
    assert_eq!(fs::read_to_string(src.join("a.txt")).unwrap(), "edited during the move");
    assert!(!src.join("b.txt").exists() && !src.join("sub").exists());
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn folder_metadata_survives_copy() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let d = scratch("meta");
    let src = d.join("src");
    fs::create_dir_all(src.join("inner")).unwrap();
    fs::write(src.join("inner/f.txt"), "x").unwrap();
    let set_mtime = |p: &Path, secs: i64| {
        let c = c_path(p).unwrap();
        let ts = [libc::timespec { tv_sec: secs, tv_nsec: 0 }, libc::timespec { tv_sec: secs, tv_nsec: 0 }];
        assert_eq!(unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), ts.as_ptr(), 0) }, 0);
    };
    let c = c_path(&src).unwrap();
    let (xname, val) = (c"com.folio.test", b"kept");
    assert_eq!(
        unsafe { libc::setxattr(c.as_ptr(), xname.as_ptr(), val.as_ptr().cast(), val.len(), 0, 0) },
        0
    );
    fs::set_permissions(&src, fs::Permissions::from_mode(0o750)).unwrap();
    set_mtime(&src.join("inner"), 978_307_200); // 2001-01-01
    set_mtime(&src, 1_000_000_000);
    let dst = d.join("dst");
    fs::create_dir(&dst).unwrap();
    // Walked (no clone) and cloned copies alike.
    for (no_clone, name) in [(true, "walked"), (false, "cloned")] {
        TEST_NO_CLONE.set(no_clone);
        let out = run_transfer(&[(src.clone(), dst.join(name))], TransferKind::Copy, ConflictPolicy::Skip, &JobProgress::default());
        TEST_NO_CLONE.set(false);
        assert!(out.err.is_none(), "{:?}", out.err);
        let copy = dst.join(name);
        let md = fs::metadata(&copy).unwrap();
        assert_eq!(md.mode() & 0o777, 0o750, "{name}");
        assert_eq!(md.mtime(), 1_000_000_000, "{name}");
        assert_eq!(fs::metadata(copy.join("inner")).unwrap().mtime(), 978_307_200, "{name}");
        let mut buf = [0u8; 16];
        let cc = c_path(&copy).unwrap();
        let n = unsafe { libc::getxattr(cc.as_ptr(), xname.as_ptr(), buf.as_mut_ptr().cast(), buf.len(), 0, 0) };
        assert_eq!(&buf[..n.max(0) as usize], b"kept", "{name}");
    }
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn undo_redo_round_trips() {
    let d = scratch("undo");
    let trash = d.join("trash");
    fs::create_dir(&trash).unwrap();
    TEST_TRASH.with(|t| *t.borrow_mut() = Some(trash.clone()));
    let dst = d.join("dst");
    fs::create_dir(&dst).unwrap();
    fs::write(d.join("f.txt"), "original").unwrap();

    // Copy → undo trashes the untouched copy → redo puts it back.
    let out = run_transfer(&[(d.join("f.txt"), dst.join("f.txt"))], TransferKind::Copy, ConflictPolicy::Skip, &JobProgress::default());
    let UndoOp::Placed(items) = transfer_undo_op(TransferKind::Copy, out.placed, false) else { panic!() };
    let (trashed, changed) = trash_unchanged(items);
    assert!(changed.is_empty() && trashed.len() == 1 && !dst.join("f.txt").exists());
    let back: Vec<_> = trashed.into_iter().map(|(orig, now)| (now, orig)).collect();
    let mut out = run_transfer(&back, TransferKind::Move, ConflictPolicy::Skip, &JobProgress::default());
    for p in &mut out.placed {
        p.stamp.get_or_insert_with(|| tree_stamp(&p.dest));
    }
    assert_eq!(fs::read_to_string(dst.join("f.txt")).unwrap(), "original");
    // Edited since → undo leaves it alone.
    let UndoOp::Placed(items) = transfer_undo_op(TransferKind::Move, out.placed, true) else { panic!() };
    std::thread::sleep(Duration::from_millis(10));
    fs::write(dst.join("f.txt"), "edited!!").unwrap();
    let (trashed, changed) = trash_unchanged(items);
    assert!(trashed.is_empty() && changed.len() == 1 && dst.join("f.txt").exists());

    // A batch that swapped two names reverts, and the inverse redoes it.
    let (a, b) = (d.join("a"), d.join("b"));
    fs::write(&a, "was b").unwrap();
    fs::write(&b, "was a").unwrap();
    let swapped = vec![(a.clone(), b.clone()), (b.clone(), a.clone())];
    let done = revert_renames(&swapped);
    assert_eq!(done.len(), 2);
    assert_eq!(fs::read_to_string(&a).unwrap(), "was a");
    let inverse: Vec<_> = done.into_iter().map(|(from, to)| (to, from)).collect();
    assert_eq!(revert_renames(&inverse).len(), 2);
    assert_eq!(fs::read_to_string(&a).unwrap(), "was b");

    // Undoing a rename never clobbers whatever took the old name since.
    let (x, y) = (d.join("x"), d.join("y"));
    fs::write(&y, "renamed").unwrap();
    fs::write(&x, "newcomer").unwrap();
    assert!(revert_renames(&[(x.clone(), y.clone())]).is_empty());
    assert_eq!(fs::read_to_string(&x).unwrap(), "newcomer");
    assert_eq!(fs::read_to_string(&y).unwrap(), "renamed");
    // Case-only renames are staged, not refused.
    let (lower, upper) = (d.join("case.txt"), d.join("CASE.txt"));
    fs::write(&lower, "c").unwrap();
    rename_no_clobber(&lower, &upper).unwrap();
    assert!(fs::read_dir(&d).unwrap().flatten().any(|e| e.file_name() == "CASE.txt"));
    TEST_TRASH.with(|t| *t.borrow_mut() = None);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn keep_both_names() {
    assert_eq!(keep_both_name("alpha.txt", 1), "alpha 2.txt");
    assert_eq!(keep_both_name("alpha.txt", 2), "alpha 3.txt");
    assert_eq!(keep_both_name("alpha 2.txt", 1), "alpha 3.txt");
    assert_eq!(keep_both_name("Folder", 1), "Folder 2");
    assert_eq!(keep_both_name(".hidden", 1), ".hidden 2");
    assert_eq!(keep_both_name("x copy", 1), "x copy 2");
    assert_eq!(keep_both_name("v 01.txt", 1), "v 01 2.txt");
    let d = scratch("keepboth");
    fs::write(d.join("n.txt"), "1").unwrap();
    let dst = d.join("dst");
    fs::create_dir(&dst).unwrap();
    let pairs = vec![(d.join("n.txt"), dst.join("n.txt")), (d.join("n.txt"), dst.join("n.txt"))];
    let out = run_transfer(&pairs, TransferKind::Copy, ConflictPolicy::KeepBoth, &JobProgress::default());
    let names: Vec<_> = out.placed.iter().map(|p| path_label(&p.dest)).collect();
    assert_eq!(names, ["n.txt", "n 2.txt"]);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn mode_and_digits_formatting() {
    assert_eq!(mode_string(0o755, true), "drwxr-xr-x (755)");
    assert_eq!(mode_string(0o640, false), "-rw-r----- (640)");
    assert_eq!(group_digits(1234567), "1,234,567");
    assert_eq!(group_digits(12), "12");
}

#[test]
fn preview_content_kinds() {
    let d = scratch("preview");
    fs::write(d.join("main.rs"), "fn main() {\n    println!(\"hi\");\n}\n").unwrap();
    fs::write(d.join("notes.md"), "# Title\n\nSome **bold** and `code`.\n\n- one\n- two\n").unwrap();
    fs::write(d.join("data.csv"), "name,qty\n\"Smith, J\",3\n\"say \"\"hi\"\"\",4\n").unwrap();
    fs::write(d.join("blob.bin"), [0u8, 159, 146, 150, 0, 1, 2]).unwrap();
    fs::create_dir(d.join("sub")).unwrap();
    fs::write(d.join("sub/a.txt"), "a").unwrap();

    match build_preview_content(&d.join("main.rs"), true) {
        PreviewContent::Text { lines, truncated } => {
            assert_eq!(lines.len(), 3);
            assert!(!truncated);
            assert!(!lines[0].spans.is_empty(), "Rust should be highlighted");
            assert_eq!(lines[1].text.as_ref(), "    println!(\"hi\");");
        }
        _ => panic!("expected text"),
    }
    match build_preview_content(&d.join("notes.md"), false) {
        PreviewContent::Markdown(b) => {
            assert!(matches!(&b[0], MdBlock::Heading(1, t) if t.text == "Title"));
            assert!(matches!(&b[1], MdBlock::Para(t) if t.text == "Some bold and code." && t.spans.len() == 2));
            assert!(b.iter().filter(|x| matches!(x, MdBlock::Item(..))).count() == 2);
        }
        _ => panic!("expected markdown"),
    }
    match build_preview_content(&d.join("data.csv"), false) {
        PreviewContent::Table { rows, .. } => {
            assert_eq!(rows[1], vec!["Smith, J".to_string(), "3".to_string()]);
            assert_eq!(rows[2][0], "say \"hi\"");
        }
        _ => panic!("expected table"),
    }
    assert!(read_text_prefix(&d.join("blob.bin")).is_none());
    match build_preview_content(&d, false) {
        PreviewContent::Listing { total, items, archive } => {
            assert!(!archive);
            assert_eq!(total, 5);
            assert_eq!(items[0], ("sub".to_string(), true), "folders first");
        }
        _ => panic!("expected listing"),
    }
    // zip listing via zipinfo.
    let zip = d.join("a.zip");
    Command::new("zip").current_dir(&d).args(["-q", "-r"]).arg(&zip).arg("sub").status().unwrap();
    match build_preview_content(&zip, false) {
        PreviewContent::Listing { archive: true, items, .. } => {
            assert!(items.iter().any(|(n, _)| n == "sub/a.txt"));
        }
        _ => panic!("expected archive listing"),
    }
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn ql_thumbnail_renders_in_process() {
    let d = scratch("qlthumb");
    let png = d.join("red.png");
    image::RgbaImage::from_pixel(64, 48, image::Rgba([255, 0, 0, 255])).save(&png).unwrap();
    let img = ql_thumbnail(&png, 512.0).expect("QuickLook thumbnail");
    let s = img.size(0);
    assert!(s.width.0 > 0 && s.height.0 > 0);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn pdf_meta_and_cg_render() {
    let d = scratch("pdf");
    let txt = d.join("doc.txt");
    let body: String = (0..400).map(|i| format!("line {i}\n")).collect();
    fs::write(&txt, body).unwrap();
    let out = Command::new("/usr/sbin/cupsfilter").arg(&txt).output().unwrap();
    let pdf = d.join("doc.pdf");
    fs::write(&pdf, out.stdout).unwrap();
    let meta = pdf_meta(&pdf).expect("meta");
    assert!(meta.count >= 2, "multi-page: {}", meta.count);
    assert!(meta.h > meta.w, "portrait page");
    let img = render_pdf_page_cg(&pdf, 1, 700).expect("render page 2");
    let s = img.size(0);
    assert_eq!(s.width.0, 700);
    assert!((s.height.0 as f64 - 700.0 * meta.h / meta.w).abs() <= 1.0);
    assert!(render_pdf_page_cg(&pdf, meta.count + 5, 700).is_none());
    assert_eq!(pdf_width_bucket(300.0), 700);
    assert_eq!(pdf_width_bucket(600.0), 1400);
    assert_eq!(pdf_width_bucket(5000.0), 2800);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn media_detection_and_details() {
    assert_eq!(media_kind(Path::new("a/clip.MOV")), Some(true));
    assert_eq!(media_kind(Path::new("song.m4a")), Some(false));
    assert_eq!(media_kind(Path::new("doc.pdf")), None);
    assert_eq!(format_duration(65.2), "1:05");
    assert_eq!(format_duration(3725.4), "1:02:05");
    let d = scratch("media");
    let aiff = d.join("hello.aiff");
    let ok = Command::new("say").arg("-o").arg(&aiff).arg("hello").status().map(|s| s.success()).unwrap_or(false);
    if ok {
        match build_preview_content(&aiff, false) {
            PreviewContent::Media { video, playable, .. } => assert!(!video && playable),
            _ => panic!("expected media"),
        }
    }
    match build_preview_content(&d.join("x.mkv").tap_write(), false) {
        PreviewContent::Media { playable, .. } => assert!(!playable),
        _ => panic!("expected media"),
    }
    let _ = fs::remove_dir_all(&d);
}

trait TapWrite {
    fn tap_write(self) -> Self;
}
impl TapWrite for PathBuf {
    fn tap_write(self) -> Self {
        fs::write(&self, b"not really a video").unwrap();
        self
    }
}

#[test]
fn pretty_keystroke_handles_minus() {
    assert_eq!(pretty_keystroke("cmd--"), "⌘-");
    assert_eq!(pretty_keystroke("cmd-shift-z"), "⌘⇧Z");
    assert_eq!(pretty_keystroke("-"), "-");
    assert_eq!(pretty_keystroke("f1"), "F1");
}

#[test]
fn toggle_hidden_keystroke_normalization() {
    let keymap = Keymap::defaults();
    let binding = keymap.get(KeyAction::ToggleHidden).unwrap();
    assert_eq!(binding, "cmd-shift-.");
    assert_eq!(pretty_keystroke(binding), "⌘⇧.");

    for input in [
        "cmd-shift-.",
        "cmd->",
        "cmd-shift->",
        "cmd-》",
        "cmd-shift-》",
        "cmd-shift-。",
    ] {
        let keystroke = gpui::Keystroke::parse(input).unwrap();
        let canonical = canon_keystroke(&keystroke);
        assert_eq!(canonical, binding, "{input}");
        assert!(matches!(keymap.action_for(&canonical), Some(KeyAction::ToggleHidden)));
    }

    for (input, expected) in [
        (">", ">"),
        (".", "."),
        ("。", "。"),
        ("》", "》"),
        ("shift->", "shift->"),
        ("shift-。", "shift-。"),
        ("cmd-。", "cmd-."),
        ("ctrl->", "ctrl-shift-."),
        ("alt-》", "alt-shift-."),
    ] {
        let keystroke = gpui::Keystroke::parse(input).unwrap();
        assert_eq!(canon_keystroke(&keystroke), expected, "{input}");
    }
}

#[test]
fn context_menu_root_never_moves_for_its_flyout() {
    let item = || MenuNode::Disabled("x".into());
    let tags = MenuNode::Sub { label: "Tags".into(), items: (0..8).map(|_| item()).collect() };
    let mut nodes: Vec<MenuNode> = (0..10).map(|_| item()).collect();
    nodes.push(tags);
    nodes.push(item());
    let win = (1100.0, 720.0);
    // Opened near the bottom: root is clamped up by its own height only.
    let closed = menu_layout(win, (300.0, 650.0), &nodes, None);
    let open = menu_layout(win, (300.0, 650.0), &nodes, Some(10));
    assert_eq!((closed.root_x, closed.root_y), (open.root_x, open.root_y), "opening the flyout moved the root");
    let root_h = 12.0 * MENU_ROW_H + 10.0;
    assert!(closed.root_y + root_h <= 720.0 - 8.0 + 0.01);
    // The tall flyout slid up to fit inside the window.
    let fly_h = 8.0 * MENU_ROW_H + 10.0;
    let off = open.fly_off.unwrap();
    assert!(open.root_y + off + fly_h <= 720.0 - 8.0 + 0.01);
    assert!(off < 10.0 * MENU_ROW_H, "flyout should slide up from its parent row");
    // Near the right edge the flyout flips to the left.
    assert!(menu_layout(win, (1000.0, 100.0), &nodes, Some(10)).flip);
    assert!(!menu_layout(win, (200.0, 100.0), &nodes, Some(10)).flip);
}

#[test]
fn keymap_conflicts() {
    let mut k = Keymap::defaults();
    // Defaults are conflict-free (⌘A in the palette and the browser is
    // fine: different contexts).
    for a in KeyAction::ALL {
        let (others, fixed) = k.conflicts(*a);
        assert!(others.is_empty() && fixed.is_none(), "{} conflicts by default", a.key());
    }
    k.set(KeyAction::Duplicate, Some("cmd-c".into()));
    assert!(k.conflicts(KeyAction::CopyFiles).0 == vec![KeyAction::Duplicate]);
    k.set(KeyAction::GetInfo, Some("space".into()));
    assert!(k.conflicts(KeyAction::GetInfo).1.is_some());
}

#[test]
fn session_keys_roundtrip() {
    for v in [ViewMode::List, ViewMode::Icons, ViewMode::Columns, ViewMode::Gallery] {
        assert!(view_mode_from_key(view_mode_key(v)) == Some(v));
    }
    for k in [SortKey::None, SortKey::Name, SortKey::Kind, SortKey::Modified, SortKey::Created, SortKey::Size] {
        assert!(sort_key_from_name(sort_key_name(k)) == Some(k));
    }
}

/// A synthetic index rooted at `/u` (paths given relative to it).
fn test_index(paths: &[(&str, bool)]) -> FileIndex {
    let root = PathBuf::from("/u");
    FileIndex {
        entries: paths
            .iter()
            .map(|&(p, is_dir)| IndexEntry::new(&root, root.join(p), is_dir))
            .collect(),
        root,
        partial: false,
    }
}

/// Home-relative paths of the hits for `q`, best first.
fn hits(index: &FileIndex, q: &str) -> Vec<String> {
    index
        .search(q, 10, &Frecency::default())
        .into_iter()
        .map(|h| h.path.strip_prefix("/u").unwrap().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn search_multi_term_any_order() {
    let index = test_index(&[
        ("Projects/folio/src/main.rs", false),
        ("Projects/other/main.rs", false),
        ("Projects/folio/README.md", false),
    ]);
    for q in ["main folio", "folio main", "src foli main"] {
        assert_eq!(hits(&index, q), vec!["Projects/folio/src/main.rs"], "{q}");
    }
}

#[test]
fn search_name_terms_outrank_path_terms() {
    let index = test_index(&[
        ("a/b/c/report/notes.txt", false),
        ("deep/er/still/report.txt", false),
    ]);
    // "report" hits the second's basename (one tier up) despite depth.
    assert_eq!(hits(&index, "report")[0], "deep/er/still/report.txt");
    // A path term narrows to files under a matching folder.
    assert_eq!(hits(&index, "report notes"), vec!["a/b/c/report/notes.txt"]);
}

#[test]
fn search_ignores_scattered_matches() {
    let index = test_index(&[
        (
            "books/(Mathematics, Finance and Risk) Mark S. Joshi - The Concepts \
                 and Practice of Mathematical Finance (2008).pdf",
            false,
        ),
        ("Documents/Projects/finder2/src/main.rs", false),
        ("Documents/Projects/finder2/src", true),
        ("projects", true),
    ]);
    assert_eq!(hits(&index, "finder2 main.rs"), vec!["Documents/Projects/finder2/src/main.rs"]);
    // A path-shaped single term matches the path, with no typo noise.
    assert_eq!(hits(&index, "projects/finder2/src")[0], "Documents/Projects/finder2/src");
    // Real abbreviations still count.
    assert_eq!(hits(&index, "fndr2")[0], "Documents/Projects/finder2/src");
}

#[test]
fn search_fzf_operators() {
    let index = test_index(&[
        ("a/notes.md", false),
        ("a/notes.txt", false),
        ("a/old-notes.md", false),
        ("old/todo.md", false),
    ]);
    let sorted = |q: &str| {
        let mut v = hits(&index, q);
        v.sort();
        v
    };
    assert_eq!(sorted("notes !old"), vec!["a/notes.md", "a/notes.txt"]);
    assert_eq!(sorted("^notes"), vec!["a/notes.md", "a/notes.txt"]);
    assert_eq!(sorted("notes md$"), vec!["a/notes.md", "a/old-notes.md"]);
    assert_eq!(hits(&index, "'d-no"), vec!["a/old-notes.md"]);
    // Negation only: nothing to rank.
    assert!(hits(&index, "!old").is_empty());
}

#[test]
fn search_folds_nfd_and_nfc() {
    let index = test_index(&[
        ("Docs/cafe\u{301}.txt", false), // NFD, as macOS stores it
        ("Docs/Me\u{301}xico", true),
        ("Docs/plain.txt", false),
    ]);
    assert_eq!(hits(&index, "café"), vec!["Docs/cafe\u{301}.txt"]);
    assert_eq!(hits(&index, "CAFÉ"), vec!["Docs/cafe\u{301}.txt"]);
    assert_eq!(hits(&index, "cafe\u{301}"), vec!["Docs/cafe\u{301}.txt"]);
    assert_eq!(hits(&index, "cafe")[0], "Docs/cafe\u{301}.txt");
    assert_eq!(hits(&index, "méx")[0], "Docs/Me\u{301}xico");
    assert_eq!(fold_query("Cafe\u{301}"), "café");
}

#[test]
fn search_stem_and_exact_signals() {
    let index = test_index(&[
        ("x/report-final.pdf", false),
        ("x/y/report.pdf", false),
        ("x/reports", true),
    ]);
    let got = hits(&index, "report");
    assert_eq!(got[0], "x/y/report.pdf");
    assert!(got.iter().position(|p| p == "x/report-final.pdf").unwrap() > 0);
    assert_eq!(hits(&index, "reports")[0], "x/reports");
}

#[test]
fn search_typo_fallback() {
    let index = test_index(&[
        ("Documents", true),
        ("Downloads", true),
        ("Music", true),
        ("Documents/foo/DocumentSummaryInformation", false),
    ]);
    assert_eq!(hits(&index, "dcouments")[0], "Documents");
    assert_eq!(hits(&index, "dwnloads")[0], "Downloads");
    assert_eq!(hits(&index, "musc")[0], "Music");
}

#[test]
fn search_highlight_ranges() {
    let index = test_index(&[("Docs/Report.pdf", false), ("Docs/Cafe\u{301}.txt", false)]);
    let f = Frecency::default();
    let hit = &index.search("rep", 1, &f)[0];
    assert_eq!(hit.title_hl, vec![0..3]);
    assert!(hit.subtitle_hl.is_empty());
    // A path-only term lights up the folder in the full-path subtitle.
    let hit = &index.search("docs rep", 1, &f)[0];
    assert_eq!(hit.title_hl, vec![0..3]);
    assert_eq!(hit.subtitle_hl, vec![3..7]); // "/u/Docs/Report.pdf"
    // NFD: the composed match maps back over base char + combining mark.
    let hit = &index.search("café", 1, &f)[0];
    assert_eq!(hit.name, "Cafe\u{301}.txt");
    assert_eq!(hit.title_hl, vec![0..6]);
}

#[test]
fn search_frecency_breaks_near_ties() {
    let index = test_index(&[("a/notes.txt", false), ("b/notes.txt", false)]);
    assert_eq!(hits(&index, "notes")[0], "a/notes.txt"); // index order
    let mut f = Frecency {
        root: PathBuf::from("/u"),
        ..Default::default()
    };
    f.folders.insert(PathBuf::from("/u/b"), 10.0);
    let top = &index.search("notes", 2, &f)[0];
    assert_eq!(top.path, PathBuf::from("/u/b/notes.txt"));
    assert!(f.bias(Path::new("/u/b/notes.txt"), false) as f64 <= MAX_FRECENCY_BIAS);
    // Never enough to lift a path-only match over a name match.
    let index = test_index(&[("b/notes/x.txt", false), ("a/notes.txt", false)]);
    assert_eq!(index.search("notes", 1, &f)[0].path, PathBuf::from("/u/a/notes.txt"));
}

#[test]
fn top_k_keeps_best_deterministically() {
    let mut t = TopK::new(3);
    for (i, r) in [5i64, 9, 1, 9, 7, 3].into_iter().enumerate() {
        t.push(r, 4, i);
    }
    assert_eq!(t.into_sorted(), vec![(9, 1), (9, 3), (7, 4)]);
}

#[test]
fn language_key_roundtrip() {
    use crate::i18n::Language;

    for (language, key) in [
        (Language::System, "system"),
        (Language::En, "en"),
        (Language::ZhCn, "zh-CN"),
    ] {
        assert_eq!(language.key(), key);
        assert_eq!(Language::from_key(key), Some(language));
    }
    for key in ["zh-cn", "zh_CN", "zh", "ZH_cn"] {
        assert_eq!(Language::from_key(key), Some(Language::ZhCn));
    }
    assert_eq!(Language::from_key("SYSTEM"), Some(Language::System));
    assert_eq!(Language::from_key("EN"), Some(Language::En));
    assert_eq!(Language::from_key("fr"), None);
    assert_eq!(crate::prefs::Prefs::default().language, Language::System);
}

#[test]
fn locale_tag_parsing() {
    use crate::i18n::{detect_system_locale, parse_locale_tag, Locale};

    for tag in ["zh-Hans-CN", "zh_CN.UTF-8", "zh-CN", "ZH-hant", "zh"] {
        assert_eq!(parse_locale_tag(tag), Locale::ZhCn, "{tag}");
    }
    for tag in ["en-US", "C", "POSIX", "", "fr-FR"] {
        assert_eq!(parse_locale_tag(tag), Locale::En, "{tag}");
    }
    assert_eq!(detect_system_locale(), Locale::En);
}

#[test]
fn i18n_strings_en_and_zh_cn() {
    use crate::i18n::{self, Language, Locale};
    use crate::keymap::KeyAction;
    use crate::model::{items_label, kind_display_label, kind_label, BatchMode, Column, SortKey};
    use crate::prefs::{set_active_prefs, Prefs};

    let defaults = Prefs::default();
    let action = KeyAction::MoveToTrash;
    let action_id = action.id();

    set_active_prefs(Prefs { language: Language::En, ..defaults });
    assert_eq!(i18n::locale(), Locale::En);
    assert_eq!(i18n::s().settings, "Settings");
    assert_eq!(items_label(1), "1 item");
    assert_eq!(items_label(2), "2 items");
    assert_eq!(action.label(), "Move to Trash");
    assert_eq!(i18n::kind_category_display("Folders"), "Folders");
    assert_eq!(kind_display_label("photo.png", false), "PNG Image");
    assert_eq!(i18n::fmt_page_of(2, 3), "2 / 3");
    assert_eq!(
        i18n::fmt_selected_summary(1, 2, 3, Some("1 KB"), 8),
        "1 folder, 2 files selected (1 KB) of 8"
    );

    set_active_prefs(Prefs { language: Language::ZhCn, ..defaults });
    assert_eq!(i18n::locale(), Locale::ZhCn);
    assert_eq!(i18n::s().settings, "设置");
    assert_eq!(items_label(1), "1 个项目");
    assert_eq!(items_label(2), "2 个项目");
    assert_eq!(action.label(), "移到废纸篓");
    assert_eq!(action.id(), action_id);
    assert_eq!(action.key(), "move_to_trash");
    assert_eq!(i18n::kind_category_display("Folders"), "文件夹");
    assert_eq!(i18n::kind_category_display("Text & Code"), "文本与代码");
    assert_eq!(kind_display_label("photo.png", false), "PNG 图像");
    assert_eq!(kind_label("photo.png", false), "PNG Image");
    assert_eq!(Column::Kind.label(), "种类");
    assert_eq!(SortKey::Created.label(), "创建日期");
    assert_eq!(BatchMode::Add.label(), "添加文本");
    assert_eq!(i18n::fmt_page_of(2, 3), "第 2 页 / 共 3 页");
    assert_eq!(
        i18n::fmt_selected_summary(1, 2, 3, Some("1 KB"), 8),
        "已选择 1 个文件夹、2 个文件（1 KB），共 8 个项目"
    );

    set_active_prefs(defaults);
    assert_eq!(i18n::locale(), Locale::En);
    assert_eq!(i18n::s().settings, "Settings");
}

#[test]
fn office_docs_use_quicklook_preview() {
    let dir = scratch("office-previews");
    // Text-like bytes would take the text preview path if the extension were ignored.
    for ext in ["docx", "pptx", "RTF"] {
        let path = dir.join(format!("document.{ext}"));
        fs::write(&path, b"document contents").unwrap();
        assert!(matches!(build_preview_content(&path, false), PreviewContent::Image(_) | PreviewContent::Nothing), "{ext}");
    }
    let package = dir.join("document.pages");
    fs::create_dir(&package).unwrap();
    assert!(matches!(build_preview_content(&package, false), PreviewContent::Image(_) | PreviewContent::Nothing));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn drop_move_filter_excludes_same_dir_and_descendant() {
    use crate::app::file_ops::filter_drop_move_sources;
    let dir = scratch("drop-filter");
    let dest = dir.join("parent/child");
    fs::create_dir_all(&dest).unwrap();
    let file = dir.join("file");
    fs::write(&file, "move").unwrap();
    assert_eq!(filter_drop_move_sources(&dest, vec![
        dest.join("already-here"), dest.clone(), dir.join("parent"), file.clone(),
    ]), [file.clone()]);
    assert!(filter_drop_move_sources(&file, vec![dir.clone()]).is_empty());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn finder_virtual_favorites_are_filtered() {
    use crate::macos::{FINDER_RECENTS_PATH, is_finder_virtual_favorite};
    assert!(!is_finder_virtual_favorite(Path::new(FINDER_RECENTS_PATH)));
    for path in [
        "/System/Library/CoreServices/Finder.app/Contents/Resources/MyLibraries/other.cannedSearch",
        "/tmp/myDocuments.cannedSearch",
        "/System/Library/CoreServices/Finder.app/Contents/Resources",
        "/tmp/foo.CannedSearch",
        "/tmp/foo.savedSearch",
    ] {
        assert!(is_finder_virtual_favorite(Path::new(path)), "{path}");
    }
    for path in ["/tmp/Documents", "/tmp/foo.savedSearch/ordinary", "/System/Library/CoreServices/Finder.app-copy"] {
        assert!(!is_finder_virtual_favorite(Path::new(path)), "{path}");
    }
}

#[test]
fn saved_search_query_parses_raw_query_plist() {
    use crate::macos::{finder_recents_query, parse_saved_search_query};

    let bundle = scratch("recents-query");
    let resources = bundle.join("Resources");
    fs::create_dir(&resources).unwrap();
    let plist = resources.join("search.savedSearch");
    let nested = "<key>RawQueryDict</key><dict><key>RawQuery</key><string>nested</string></dict>";
    for (raw, expected) in [("", "nested"), ("<key>RawQuery</key><string>a &amp;&amp; b</string>", "a && b")] {
        let xml = format!(r#"<plist version="1.0"><dict>{nested}{raw}</dict></plist>"#);
        assert_eq!(parse_saved_search_query(xml.as_bytes()).as_deref(), Some(expected));
        fs::write(&plist, xml).unwrap();
        assert!(Command::new("/usr/bin/plutil").args(["-convert", "binary1"]).arg(&plist).status().unwrap().success());
        assert_eq!(finder_recents_query(&bundle), expected);
    }
    fs::write(&plist, b"invalid").unwrap();
    assert!(finder_recents_query(&bundle).starts_with("(kMDItemLastUsedDate = "));
    fs::remove_dir_all(bundle).unwrap();
}

#[test]
fn mdfind_last_used_parses_filters_and_sorts_newest_first() {
    use crate::macos::parse_mdfind_last_used;

    let home = Path::new("/Users/test");
    let mut output = Vec::new();
    for (name, seconds) in [
        ("Documents/with spaces.txt", 5), ("Library/Mobile Documents/notes", 2),
        ("Library/CloudStorage/notes", 2), ("Library/Caches/ignored", 9),
        ("Library/CloudStorageBackup/ignored", 9), (".hidden", 6),
        ("folder/.hidden/notes", 3), ("nested/.Trash/deleted", 9),
        ("Documents/with spaces.txt", 1), ("Downloads/notes", 1),
    ] {
        output.extend(format!("/Users/test/{name}\n kMDItemLastUsedDate = 1970-01-01 08:00:0{seconds} +0800\0").bytes());
    }
    output.extend_from_slice(b"/Users/test/invalid kMDItemLastUsedDate = bad\0/Users/test/null kMDItemLastUsedDate = (null)\0");
    output.extend_from_slice(b"/Users/tester/outside kMDItemLastUsedDate = 1970-01-01 00:00:09 +0000\0\xff\0");

    let item = |name: &str, secs| (home.join(name), Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs)));
    let expected = [
        item("Documents/with spaces.txt", 5), item("Library/CloudStorage/notes", 2),
        item("Library/Mobile Documents/notes", 2), item("Downloads/notes", 1),
    ];
    assert_eq!(parse_mdfind_last_used(&output, home, false, 300), expected);
    assert_eq!(parse_mdfind_last_used(&output, home, false, 2), expected[..2]);
    let mut hidden = expected.to_vec();
    hidden.insert(0, item(".hidden", 6));
    hidden.insert(2, item("folder/.hidden/notes", 3));
    assert_eq!(parse_mdfind_last_used(&output, home, true, 300), hidden);
}

#[test]
fn finder_recents_tab_has_no_parent_and_friendly_label() {
    use crate::i18n::{favorite_display, Language};
    let dir = crate::macos::fav_path("recents");
    assert_eq!(dir, Path::new(crate::macos::FINDER_RECENTS_PATH));
    assert_eq!(Tab::new(dir.clone()).parent_dir(), None);
    for (language, label) in [(Language::En, "Recents"), (Language::ZhCn, "最近使用")] {
        set_active_prefs(Prefs { language, ..Prefs::default() });
        assert_eq!(path_label(&dir), label);
        assert_eq!(favorite_display("recents"), label);
    }
    set_active_prefs(Prefs::default());
}

#[test]
fn finder_recents_entries_use_real_targets_and_skip_vanished_files() {
    use crate::fs_listing::recents_entries;

    let dir = scratch("recents-metadata");
    let folder = dir.join("folder");
    let package = dir.join("slides.KEY");
    let file = dir.join("report.txt");
    fs::create_dir(&folder).unwrap();
    fs::create_dir(&package).unwrap();
    fs::write(&file, b"hello").unwrap();
    let last_used = Some(SystemTime::UNIX_EPOCH);
    let items = [file.clone(), dir.join("gone"), package.clone(), folder.clone()].map(|p| (p, last_used));
    for full in [false, true] {
        let rows = recents_entries(&items, full);
        assert_eq!(rows.iter().map(|e| e.path(&dir)).collect::<Vec<_>>(), [file.clone(), package.clone(), folder.clone()]);
        assert!(rows.iter().all(|e| e.loaded == full && e.target.is_some()));
        assert!(!rows[0].is_dir && !rows[1].is_dir && rows[2].is_dir);
        assert_eq!(rows[0].size, if full { 5 } else { 0 });
        assert_eq!(rows[2].size, 0);
        assert_eq!(rows[0].modified, if full { fs::metadata(&file).unwrap().modified().ok() } else { last_used });
        assert_eq!(rows[0].created.is_some(), full);
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn finder_recents_restores_spotlight_order_after_sorting_and_grouping() {
    let mut tab = Tab::new(PathBuf::from(crate::macos::FINDER_RECENTS_PATH));
    for name in ["z.pdf", "a.png", "b.pdf"] {
        let mut e = entry(name, false, 0, None);
        e.target = Some(Path::new("/Documents").join(name));
        tab.entries.push(e);
    }
    let names = |tab: &Tab| tab.entries.iter().map(|e| e.name.clone()).collect::<Vec<_>>();
    set_active_prefs(Prefs { group_by_kind: false, ..Prefs::default() });
    tab.sort_key = SortKey::Name;
    tab.resort();
    assert_eq!(names(&tab), ["a.png", "b.pdf", "z.pdf"]);
    set_active_prefs(Prefs { group_by_kind: true, ..Prefs::default() });
    tab.sort_key = SortKey::None;
    tab.resort();
    assert_eq!(names(&tab), ["a.png", "z.pdf", "b.pdf"]);
    assert_eq!(tab.group_marks.len(), 2);
    set_active_prefs(Prefs { group_by_kind: false, ..Prefs::default() });
    tab.resort();
    assert!(tab.group_marks.is_empty());
    assert_eq!(names(&tab), ["z.pdf", "a.png", "b.pdf"]);
    set_active_prefs(Prefs::default());
}

#[test]
fn icloud_app_containers_merges_sibling_documents_dirs() {
    use crate::fs_listing::merge_icloud_app_containers;
    use crate::macos::{icloud_app_containers_in, icloud_container_for_docs, icloud_drive_root};

    let temp = scratch("icloud-app-containers");
    let mobile = temp.join("Mobile Documents");
    let cloud_docs = mobile.join("com~apple~CloudDocs");
    let docs = mobile.join("iCloud~md~obsidian/Documents");
    for path in [&docs, &cloud_docs.join("Documents"), &mobile.join(".private/Documents"),
                 &mobile.join("com~apple~private/Documents"), &mobile.join("iCloud~empty")] {
        fs::create_dir_all(path).unwrap();
    }
    for hidden in [mobile.join("hidden-wrapper"), mobile.join("hidden-docs/Documents")] {
        fs::create_dir_all(hidden.join("Documents")).unwrap();
        assert!(std::process::Command::new("/usr/bin/chflags").arg("hidden").arg(hidden).status().unwrap().success());
    }
    fs::write(mobile.join("file"), b"").unwrap();
    for with_metadata in [false, true] {
        let containers = icloud_app_containers_in(&mobile, with_metadata);
        assert_eq!(containers.len(), 1);
        let app = &containers[0];
        assert_eq!(app.name, "obsidian");
        assert!(app.is_dir);
        assert_eq!(app.target.as_deref(), Some(docs.as_path()));
        assert_eq!(app.path(&cloud_docs), docs);
        assert_eq!(app.loaded, with_metadata);
        assert_eq!(app.modified.is_some(), with_metadata);

        let normal = entry("notes", true, 0, None);
        assert_eq!(normal.path(&cloud_docs), cloud_docs.join("notes"));
        let mut listing = vec![normal];
        merge_icloud_app_containers(&cloud_docs, &mut listing, containers.clone());
        assert_eq!(listing.len(), 2);
        listing[1].name = "Other label".into();
        merge_icloud_app_containers(&cloud_docs, &mut listing, containers.clone());
        assert_eq!(listing.len(), 2, "duplicate target");
        let mut listing = vec![entry("OBSIDIAN", true, 0, None)];
        merge_icloud_app_containers(&cloud_docs, &mut listing, containers.clone());
        assert_eq!(listing.len(), 1, "duplicate display name");
    }
    assert_eq!(path_label(&docs), "obsidian");
    assert_eq!(Tab::new(docs).parent_dir(), Some(icloud_drive_root()));
    assert_eq!(icloud_container_for_docs(&cloud_docs.join("Documents")), None);
    fs::remove_dir_all(temp).unwrap();
}

#[test]
fn icloud_path_label_is_friendly() {
    assert_eq!(path_label(Path::new("/test/Library/Mobile Documents/com~apple~CloudDocs")), "iCloud Drive");
    assert_eq!(path_label(Path::new("/test/com~apple~CloudDocs/Folder")), "Folder");
}

#[test]
fn directory_listing_preserves_read_errors() {
    let dir = scratch("listing-errors");
    let missing = dir.join("missing");
    for read in [crate::fs_listing::read_entries_result, crate::fs_listing::read_entries_fast_result] {
        assert!(read(&dir).unwrap().is_empty());
        assert_eq!(read(&missing).err().unwrap().kind(), std::io::ErrorKind::NotFound);
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn finder_archive_resolves_visible_directory_bookmarks_in_order() {
    use objc2_foundation::{NSDataBase64EncodingOptions, NSURL, NSURLBookmarkCreationOptions};
    use crate::macos::{finder_favorites_in, FinderFavoritesStatus};
    assert!(crate::macos::parse_sfl_favorites_bytes(b"invalid").is_none());
    let dir = scratch("finder-pins").canonicalize().unwrap();
    let bookmark = |p: &Path| NSURL::from_file_path(p).unwrap()
        .bookmarkDataWithOptions_includingResourceValuesForKeys_relativeToURL_error(
            NSURLBookmarkCreationOptions::empty(), None, None,
        ).unwrap().base64EncodedStringWithOptions(NSDataBase64EncodingOptions::empty()).to_string();
    let custom = dir.join("自定义收藏");
    let hidden = dir.join("hidden");
    fs::create_dir(&custom).unwrap();
    fs::create_dir(&hidden).unwrap();
    let uid = |n| format!("<dict><key>CF$UID</key><integer>{n}</integer></dict>");
    let xml = format!(r#"<plist version="1.0"><dict><key>$objects</key><array>
        <string>$null</string>
        <dict><key>NS.keys</key><array>{}</array><key>NS.objects</key><array>{}</array></dict>
        <string>items</string>
        <dict><key>NS.objects</key><array>{}{}{}{}</array></dict>
        <dict><key>Bookmark</key><data>{}</data></dict>
        <dict><key>Bookmark</key><data>{}</data><key>visibility</key><integer>1</integer></dict>
        <dict><key>NS.keys</key><array>{}</array><key>NS.objects</key><array>{}</array></dict>
        <string>bookmark</string><dict><key>NS.data</key>{}</dict><data>{}</data>
        </array><key>$top</key><dict><key>root</key>{}</dict></dict></plist>"#,
        uid(2), uid(3), uid(6), uid(5), uid(4), uid(4),
        bookmark(Path::new("/Applications")), bookmark(&hidden), uid(7), uid(8), uid(9), bookmark(&custom), uid(1));
    let archive = |version| dir.join(format!("com.apple.LSSharedFileList.FavoriteItems.sfl{version}"));
    assert!(matches!(finder_favorites_in(&dir), Err(FinderFavoritesStatus::Unavailable)));
    let path = archive(3);
    fs::write(&path, xml).unwrap();
    assert!(Command::new("/usr/bin/plutil").args(["-convert", "binary1"]).arg(&path).status().unwrap().success());
    // The newest mtime wins, with the higher version breaking a tie.
    fs::write(archive(2), b"invalid").unwrap();
    fs::write(archive(4), b"invalid").unwrap();
    let stamp = SystemTime::now() - Duration::from_secs(10);
    for (path, time) in [(archive(2), stamp), (path, stamp), (archive(4), stamp - Duration::from_secs(5))] {
        fs::File::options().write(true).open(path).unwrap().set_modified(time).unwrap();
    }
    let favorites = finder_favorites_in(&dir).expect("read the newest Finder favorites");
    assert_eq!(favorites.len(), 2);
    assert_eq!(favorites[0].path, custom);
    assert_eq!(favorites[0].slug, None);
    assert_eq!(favorites[0].label, "自定义收藏");
    assert_eq!(favorites[1].slug, Some("applications"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cloud_access_probe_detects_permission_denied() {
    use crate::macos::cloud_access_probe;
    use std::os::unix::fs::PermissionsExt;

    let dir = scratch("cloud-access");
    let icloud = dir.join("iCloud");
    let storage = dir.join("CloudStorage");
    let legacy = dir.join("Dropbox");
    let drive = storage.join("GoogleDrive-account");
    let onedrive = storage.join("OneDrive-Personal");
    let probe = || cloud_access_probe(&icloud, &storage, &legacy);
    assert_eq!(probe(), (Vec::new(), false));

    for path in [&icloud, &drive, &onedrive, &legacy] {
        fs::create_dir_all(path).unwrap();
    }
    fs::write(storage.join("file"), b"").unwrap();
    let expected = vec![
        ("iCloud Drive".to_owned(), icloud.clone()),
        ("Google Drive".to_owned(), drive.clone()),
        ("OneDrive".to_owned(), onedrive.clone()),
        ("Dropbox".to_owned(), legacy.clone()),
    ];
    assert_eq!(probe(), (expected.clone(), false));

    for denied in [&icloud, &storage, &drive, &legacy] {
        let original = fs::metadata(denied).unwrap().permissions();
        fs::set_permissions(denied, fs::Permissions::from_mode(0o000)).unwrap();
        let result = probe();
        fs::set_permissions(denied, original).unwrap();
        let readable = expected.iter().filter(|(_, path)| !path.starts_with(denied)).cloned().collect();
        assert_eq!(result, (readable, true), "{}", denied.display());
    }
    assert_eq!(probe(), (expected, false));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn finder_favorites_distinguishes_denied_directory_and_file() {
    use crate::macos::{finder_favorites_in, FinderFavoritesStatus};
    use std::os::unix::fs::PermissionsExt;

    let dir = scratch("finder-favorites-permissions");
    let file = dir.join("com.apple.LSSharedFileList.FavoriteItems.sfl4");
    fs::write(&file, b"invalid").unwrap();
    for path in [&file, &dir] {
        let original = fs::metadata(path).unwrap().permissions();
        fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
        let result = finder_favorites_in(&dir);
        fs::set_permissions(path, original).unwrap();
        assert!(matches!(result, Err(FinderFavoritesStatus::PermissionDenied)), "{}", path.display());
    }
    assert!(matches!(finder_favorites_in(&dir), Err(FinderFavoritesStatus::Unavailable)));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn icon_label_overflow_detects_long_ascii_and_cjk_names() {
    use crate::ui_widgets::icon_label_overflow_px;
    assert_eq!(icon_label_overflow_px("readme", 72.0), 0.0);
    assert_eq!(icon_label_overflow_px("文档", 25.0), 0.0);
    assert!(icon_label_overflow_px("annual-report-2026.pdf", 72.0) > 60.0);
    assert!(icon_label_overflow_px("项目年度财务报告", 72.0) > 15.0);
}

#[test]
fn gallery_preview_fit_clamps_within_viewport_preserving_aspect() {
    use crate::app::views::fit_gallery_preview_size as fit;
    assert_eq!(fit(1200.0, 600.0, 800.0, 120.0, 560.0), (240.0, 120.0));
    assert_eq!(fit(600.0, 1200.0, 80.0, 500.0, 560.0), (80.0, 160.0));
    assert_eq!(fit(1000.0, 500.0, 900.0, 900.0, 560.0), (560.0, 280.0));
    assert_eq!(fit(100.0, 200.0, 20.0, -4.0, 560.0), (0.0, 0.0));
    assert_eq!(fit(0.0, 0.0, 80.0, 80.0, 560.0), (0.0, 0.0));
}

#[test]
fn closing_all_tabs_keeps_an_empty_pane_ready_for_folder_drops() {
    use crate::model::Pane;
    let mut panes = vec![Pane::new("/a".into())];
    panes[0].insert_folders(1, vec!["/b".into(), "/c".into()]);
    Pane::close_tab(&mut panes, 0, 0).unwrap();
    assert_eq!(panes[0].active, 1);
    assert_eq!(panes[0].active_tab().current_dir, Path::new("/c"));
    Pane::close_tab(&mut panes, 0, 1).unwrap();
    let last = Pane::close_tab(&mut panes, 0, 0).unwrap();
    assert_eq!(panes.len(), 1);
    let pane = &mut panes[0];
    assert_eq!(last.current_dir, Path::new("/b"));
    assert!(pane.tabs.is_empty());
    assert_eq!(pane.active, 0);
    assert!(pane.remove_tab(0).is_none());

    pane.insert_folders(usize::MAX, vec!["/d".into()]);
    pane.insert_folders(0, vec!["/e".into(), "/f".into()]);
    let order: Vec<_> = pane.tabs.iter().map(|t| t.current_dir.as_path()).collect();
    assert_eq!(order, [Path::new("/e"), Path::new("/f"), Path::new("/d")]);
    assert_eq!(pane.active, 1);
}

#[test]
fn folder_split_drops_fill_empty_then_create_or_reuse_right_pane() {
    use crate::model::Pane;
    let mut panes = vec![Pane::new("/a".into())];
    panes[0].remove_tab(0);
    assert_eq!(Pane::split_folders(&mut panes, vec!["/b".into()]), Some(0));
    assert_eq!(panes.len(), 1);
    assert_eq!(Pane::split_folders(&mut panes, vec![]), None);
    assert_eq!(panes.len(), 1);
    assert_eq!(Pane::split_folders(&mut panes, vec!["/c".into(), "/d".into()]), Some(1));
    assert_eq!(panes[1].active_tab().current_dir, Path::new("/d"));
    assert_eq!(Pane::split_folders(&mut panes, vec!["/e".into()]), Some(1));
    assert_eq!(panes.len(), 2);
    assert_eq!(panes[0].active_tab().current_dir, Path::new("/b"));
    assert_eq!(panes[1].tabs.len(), 3);
    assert_eq!(panes[1].active_tab().current_dir, Path::new("/e"));
    Pane::close_tab(&mut panes, 0, 0).unwrap();
    assert_eq!(panes.len(), 1);
    assert_eq!(panes[0].active_tab().current_dir, Path::new("/e"));
}

#[test]
fn space_preview_preferences_and_shortcuts_round_trip() {
    use crate::config::{prefs_from_text, prefs_text};
    use crate::prefs::SpacePreviewMode::{Inspector, QuickLook};

    for legacy in ["preview=true\n", "space_preview=unknown\n"] {
        assert_eq!(prefs_from_text(legacy).space_preview, Inspector);
    }
    for (mode, key, shifted) in [(Inspector, "inspector", QuickLook), (QuickLook, "quicklook", Inspector)] {
        let text = prefs_text(&Prefs { space_preview: mode, ..Prefs::default() });
        assert!(text.lines().any(|line| line == format!("space_preview={key}")));
        let restored = prefs_from_text(&text).space_preview;
        assert_eq!(restored.for_shortcut(false), mode);
        assert_eq!(restored.for_shortcut(true), shifted);
    }
}

#[test]
fn icon_thumbnail_eligibility_and_cache_limits() {
    use crate::icon_thumbnail::{eligible, IconThumbnails, ThumbnailKey};
    for path in ["folder.png", "folder"] {
        assert!(!eligible(Path::new(path), true));
    }
    for path in ["Folio.app", "archive.tar", "archive.ZIP", "archive.tar.gz", "disk.dmg"] {
        assert!(!eligible(Path::new(path), false));
    }
    for path in ["photo.HEIC", "document.pdf", "clip.mov", "sheet.xlsx"] {
        assert!(eligible(Path::new(path), false));
    }

    let mut cache = IconThumbnails::default();
    let entry = Entry::unloaded("photo.jpg".into(), false);
    let key = |i| ThumbnailKey::new(&PathBuf::from(format!("{i}.jpg")), &entry);
    for i in 0..4 {
        assert!(cache.reserve(&key(i)));
        assert!(!cache.reserve(&key(i)));
    }
    assert!(!cache.reserve(&key(4)));
    let img = preview_test_image(1, 1);
    cache.complete(key(0), Some(img.clone()));
    for i in 1..4 {
        cache.complete(key(i), None);
        assert!(!cache.reserve(&key(i)), "negative result should be cached");
    }
    for i in 4..129 {
        assert!(cache.reserve(&key(i)));
        let evicted = cache.complete(key(i), None);
        assert_eq!(evicted, (i == 128).then(|| img.clone()));
    }
    assert!(cache.reserve(&key(0)), "oldest entry should have been evicted");
    assert!(!cache.reserve(&key(128)));
    let mut changed = entry.clone();
    changed.modified = Some(SystemTime::UNIX_EPOCH);
    assert!(cache.reserve(&ThumbnailKey::new(Path::new("128.jpg"), &changed)));
}

#[test]
fn window_cascade_offsets_and_wraps_on_its_display() {
    use gpui::{point, px, size, Bounds};
    let display = Bounds::new(point(px(0.), px(0.)), size(px(1440.), px(900.)));
    let initial = Bounds::new(point(px(100.), px(50.)), size(px(1100.), px(720.)));
    let next = crate::cascade_bounds(initial, display);
    assert_eq!(next.origin, point(px(128.), px(78.)));
    assert_eq!(next.size, initial.size);
    let edge = Bounds::new(point(px(330.), px(170.)), initial.size);
    assert_eq!(crate::cascade_bounds(edge, display).origin, display.origin);
}

#[test]
fn dock_menu_orders_actions_and_preserves_unique_folder_payloads() {
    use gpui::MenuItem;
    use crate::{dock_menu_items, DockAction, NewWindow};
    let s = crate::i18n::s();
    let dir = scratch("dock-recents");
    let recent: Vec<_> = (0..12).rev().map(|i| dir.join(i.to_string()).join("同名")).collect();
    for path in &recent {
        fs::create_dir_all(path).unwrap();
    }
    let file = dir.join("file");
    fs::write(&file, "").unwrap();
    let mut history = vec![dir.join("missing"), recent[0].clone(), file];
    history.extend(recent.iter().cloned()); // duplicate newest, distinct folders with identical labels
    let menu = dock_menu_items(&history, || panic!("unexpected fallback"));
    assert_eq!(menu.len(), 16);
    assert!(matches!(&menu[0], MenuItem::Action { name, action, .. }
        if name.as_ref() == s.new_window && action.as_any().is::<NewWindow>()));
    assert!(matches!(menu[2], MenuItem::Separator) && matches!(menu[5], MenuItem::Separator));
    let payload = |i: usize| match &menu[i] {
        MenuItem::Action { action, .. } => action.as_any().downcast_ref::<DockAction>().unwrap(),
        _ => panic!("expected action"),
    };
    for (index, expected) in [(1, DockAction::Find), (3, DockAction::GoToFolder), (4, DockAction::Connect)] {
        assert!(payload(index) == &expected);
    }
    for (i, path) in recent.iter().take(10).enumerate() {
        assert!(payload(i + 6) == &DockAction::Folder(path.clone()));
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn dock_menu_uses_last_directory_when_no_recent_directory_survives() {
    use crate::{dock_menu_items, DockAction};
    use gpui::MenuItem;
    let dir = scratch("dock-fallback");
    for history in [vec![], vec![dir.join("missing")]] {
        let menu = dock_menu_items(&history, || dir.clone());
        assert_eq!(menu.len(), 7);
        assert!(matches!(&menu[6], MenuItem::Action { action, .. }
            if action.as_any().downcast_ref::<DockAction>() == Some(&DockAction::Folder(dir.clone()))));
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn quick_look_uses_visible_order_and_starts_at_the_anchor() {
    let mut tab = Tab::new(PathBuf::from("/folder"));
    tab.entries = ["z.txt", "a.txt", "b.txt", "m.txt"].map(|name| Entry::unloaded(name.into(), false)).into();
    let paths = ["z.txt", "a.txt", "b.txt", "m.txt"].map(|name| tab.current_dir.join(name));
    assert_eq!(tab.preview_items(|| tab.display_paths()), (vec![], 0));
    tab.selection.insert(paths[2].clone());
    assert_eq!(tab.preview_items(|| tab.display_paths()), (vec![paths[2].clone()], 0));
    tab.anchor = Some(paths[2].clone());
    for selection in [Default::default(), [paths[2].clone()].into()] {
        tab.selection = selection;
        assert_eq!(tab.preview_items(|| tab.display_paths()), (vec![paths[2].clone()], 0));
    }
    tab.find_query = Some("txt".into());
    tab.find_results = vec![3, 2, 0];
    assert_eq!(tab.preview_items(|| tab.display_paths()), (vec![paths[2].clone()], 0));

    tab.selection = [paths[0].clone(), paths[2].clone(), paths[1].clone()].into();
    tab.anchor = Some(paths[0].clone());
    assert_eq!(tab.preview_items(|| tab.display_paths()), (vec![paths[2].clone(), paths[0].clone()], 1));
    tab.find_results.clear();
    assert_eq!(tab.preview_items(|| tab.display_paths()), (vec![], 0));
}

#[test]
fn new_window_inspector_visibility_follows_space_preview_mode() {
    use crate::prefs::SpacePreviewMode::{Inspector, QuickLook};

    assert!(QuickLook.inspector_starts_closed());
    assert!(!Inspector.inspector_starts_closed());
}

#[test]
fn superseded_quick_look_show_and_sync_are_stale() {
    use crate::macos::quick_look::Presentation;

    let show = Presentation::next();
    let sync = Presentation::current();
    assert!(show.is_current() && sync.is_current());
    let close = Presentation::next();
    assert!(!show.is_current() && !sync.is_current());
    assert!(close.is_current());
    let reopen = Presentation::next();
    assert!(!close.is_current() && reopen.is_current());
}

#[test]
fn quick_look_steps_with_all_four_arrow_keys_and_clamps_at_each_end() {
    use crate::macos::quick_look::{arrow_delta, arrow_index};
    for (key, delta, next, end) in [
        (123, (-1, 0), 1, 0), (124, (1, 0), 3, 3),
        (126, (0, -1), 1, 0), (125, (0, 1), 3, 3),
    ] {
        assert_eq!(arrow_delta(key), Some(delta));
        assert_eq!(arrow_index(delta, 2, 4), next);
        assert_eq!(arrow_index(delta, end, 4), end);
    }
    assert_eq!(arrow_delta(49), None);
}

#[test]
fn quick_look_source_rect_uses_clipped_points_and_view_orientation() {
    use crate::macos::quick_look::source_rect;
    use gpui::{point, px, size, Bounds};
    use objc2_foundation::{NSPoint, NSRect, NSSize};

    let bounds = |x, y, w, h| Bounds::new(point(px(x), px(y)), size(px(w), px(h)));
    let view = NSRect::new(NSPoint::new(3., 5.), NSSize::new(400., 300.));
    let mask = bounds(10., 20., 200., 100.);
    let visible = bounds(5., 15., 30., 45.).intersect(&mask);
    let screen = |mut rect: NSRect| {
        rect.origin.x -= 500.;
        rect.origin.y += 90.;
        rect
    };
    for (flipped, y) in [(true, 115.), (false, 335.)] {
        let expected = NSRect::new(NSPoint::new(-487., y), NSSize::new(25., 40.));
        assert_eq!(source_rect(visible, view, flipped, screen), expected);
        for hidden in [bounds(220., 30., 10., 20.), bounds(10., 30., 0., 20.)] {
            assert_eq!(source_rect(hidden.intersect(&mask), view, flipped, screen), NSRect::ZERO);
        }
    }
}

#[test]
fn closing_a_window_stops_its_idle_watcher() {
    use futures::channel::mpsc::{unbounded, TryRecvError};
    let (tx, mut rx) = unbounded();
    let watcher = FolderWatcher::spawn(tx).expect("watcher");
    drop(watcher);
    let start = Instant::now();
    while !matches!(rx.try_recv(), Err(TryRecvError::Closed)) {
        assert!(start.elapsed() < Duration::from_secs(2), "idle watcher did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn preview_test_image(width: u32, height: u32) -> std::sync::Arc<gpui::RenderImage> {
    std::sync::Arc::new(gpui::RenderImage::new(vec![image::Frame::new(
        image::RgbaImage::new(width, height),
    )]))
}

#[test]
fn gallery_cache_returns_replaced_and_lru_images() {
    use crate::preview::{insert_gallery_preview, lookup_preview, remove_gallery_preview};
    let path = |i: usize| PathBuf::from(format!("gallery/{i}"));
    let first = preview_test_image(1, 1);
    let second = preview_test_image(1, 1);
    assert!(insert_gallery_preview(path(0), Some(first.clone())).is_empty());
    assert!(insert_gallery_preview(path(1), Some(second.clone())).is_empty());
    for i in 2..16 {
        assert!(insert_gallery_preview(path(i), None).is_empty());
    }
    assert_eq!(lookup_preview(&path(0)), Some(Some(first.clone())));
    assert_eq!(insert_gallery_preview(path(16), None), vec![second]);
    assert_eq!(lookup_preview(&path(1)), None);
    assert_eq!(insert_gallery_preview(path(0), None), vec![first]);
    assert_eq!(lookup_preview(&path(0)), Some(None));
    let img = preview_test_image(1, 1);
    insert_gallery_preview(path(0), Some(img.clone()));
    assert_eq!(remove_gallery_preview(&path(0)), Some(img));
    assert_eq!(lookup_preview(&path(0)), None);
}

#[test]
fn gallery_and_pdf_caches_enforce_32_mib() {
    use crate::preview::{cache_pdf_page, cached_pdf_page, insert_gallery_preview, insert_pdf_page,
        lookup_pdf_page, lookup_preview};
    // Each cache holds exactly eight 4 MiB pages, then returns the coldest.
    let page = preview_test_image(1024, 1024);
    let pdf = PathBuf::from("budget.pdf");
    let gallery = |i| PathBuf::from(format!("image-{i}"));
    for i in 0..9 {
        let expected = if i == 8 { vec![page.clone()] } else { Vec::new() };
        assert_eq!(insert_gallery_preview(gallery(i), Some(page.clone())), expected);
        assert_eq!(cache_pdf_page((pdf.clone(), i, 1024), page.clone()), expected);
        assert_eq!(insert_pdf_page(pdf.clone(), i, Some(page.clone())), expected);
    }
    for i in 0..9 {
        assert_eq!(lookup_preview(&gallery(i)).is_some(), i != 0);
        assert_eq!(cached_pdf_page(&pdf, i, 1024).1, i != 0);
        assert_eq!(lookup_pdf_page(&pdf, i).is_some(), i != 0);
    }

    // An uncacheable page neither evicts useful entries nor exceeds the budget.
    let oversized = preview_test_image(2048, 4097);
    assert_eq!(cache_pdf_page((pdf.clone(), 9, 2800), oversized.clone()), vec![oversized]);
    assert_eq!(cached_pdf_page(&pdf, 9, 2800), (None, false));
    assert!(cached_pdf_page(&pdf, 8, 1024).1);
}

#[test]
fn inspector_cache_evicts_media_posters_and_images() {
    use std::sync::Arc;
    use crate::preview::{cache_preview, cached_preview};
    let dir = scratch("inspector-cache");
    let path = |i| dir.join(format!("entry-{i}"));
    let poster = preview_test_image(1024, 1024);
    let img = preview_test_image(1024, 1024);
    let stamp = (None, 0);
    let media = PreviewContent::Media {
        poster: Some(poster.clone()), video: true, playable: false, details: Vec::new(),
    };
    assert!(cache_preview(path(0), stamp, Arc::new(media)).is_empty());
    let content = Arc::new(PreviewContent::Image(img.clone()));
    for i in 1..8 {
        assert!(cache_preview(path(i), stamp, content.clone()).is_empty());
    }
    assert_eq!(cache_preview(path(8), stamp, content), vec![poster]);
    assert!(cached_preview(&path(0)).is_none());
    for i in 9..17 {
        assert!(cache_preview(path(i), stamp, Arc::new(PreviewContent::Nothing)).is_empty());
    }
    assert!(cached_preview(&path(1)).is_some());
    assert_eq!(cache_preview(path(17), stamp, Arc::new(PreviewContent::Nothing)), vec![img]);
    assert!(cached_preview(&path(2)).is_none());
    assert!(cached_preview(&path(1)).is_some());
    fs::remove_dir(dir).unwrap();
}

#[test]
fn file_index_caps_the_walk_and_preserves_original_paths() {
    use std::os::unix::ffi::OsStrExt;
    use std::sync::atomic::AtomicBool;
    use crate::search::INDEX_MAX_ENTRIES;
    let dir = scratch("bounded-index");
    for i in 0..10 {
        fs::write(dir.join(format!("File-{i}")), "").unwrap();
    }
    assert_eq!(INDEX_MAX_ENTRIES, 300_000);
    let index = FileIndex::build_with_limit(dir.clone(), 4, &AtomicBool::new(false));
    assert!(index.partial);
    assert_eq!(index.entries.len(), 4);
    let hits = index.search("file", 10, &Frecency::default());
    assert_eq!(hits.len(), 4);
    assert!(hits.iter().all(|h| h.path == dir.join(&h.name) && h.path.is_file()));
    let cancelled = FileIndex::build(dir.clone(), &AtomicBool::new(true));
    assert!(cancelled.entries.is_empty());

    let raw = dir.join(std::ffi::OsStr::from_bytes(b"report-\xff.txt"));
    let index = FileIndex {
        entries: vec![IndexEntry::new(&dir, raw.clone(), false)],
        root: dir.clone(),
        partial: false,
    };
    assert_eq!(index.search("report", 1, &Frecency::default())[0].path, raw);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn metadata_caches_bound_growth_and_prune_expired_stats() {
    use crate::fs_listing::{store_column_listing, StatCache, COL_ENTRIES};
    use crate::preview::{INFO_CACHE, PDF_META};
    let info = gather_info(Path::new("/nonexistent-folio-test-file"));
    for i in 0..320 {
        let path = PathBuf::from(format!("dir/{i}"));
        store_column_listing(path.clone(), Vec::new(), false);
        info_cache_insert(path.clone(), info.clone(), None);
        PDF_META.with(|c| c.borrow_mut().insert(path, (None, None)));
        assert!(COL_ENTRIES.with(|c| c.borrow().len()) <= 64);
        assert!(INFO_CACHE.with(|c| c.borrow().len()) <= 256);
        assert!(PDF_META.with(|c| c.borrow().len()) <= 128);
    }
    let ttl = Duration::from_secs(3);
    let mut stats = StatCache::new(ttl);
    let now = Instant::now();
    for i in 0..4096 {
        stats.insert(PathBuf::from(i.to_string()), true, now);
        assert!(stats.len() <= 2048);
    }
    assert!(stats.get(Path::new("4095")).is_some());
    stats.insert("new".into(), false, now + ttl + Duration::from_millis(1));
    assert_eq!(stats.len(), 1);
    assert!(stats.get(Path::new("4095")).is_none());
}

#[test]
fn search_operator_shortlist_reconstructs_ranked_paths() {
    use crate::search::{palette_operator_search, FilterQuery};
    let root = PathBuf::from("/u");
    let entries = (0..600).rev().map(|i| {
        IndexEntry::new(&root, root.join(format!("Docs/report-{i:03}.PDF")), false)
    }).collect();
    let index = FileIndex { entries, root, partial: false };
    let search = |query| palette_operator_search(&FilterQuery::parse(query), Some(&index), &index.root);
    let results = search("ext:pdf");
    assert_eq!(results.len(), 40);
    for (i, item) in results.iter().enumerate() {
        let expected = index.root.join(format!("Docs/report-{i:03}.PDF"));
        assert!(matches!(&item.action, Action::Open(path, false) if *path == expected));
    }
    assert_eq!(search("report-598 ext:pdf")[0].title, "report-598.PDF");
}
