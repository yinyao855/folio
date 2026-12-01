use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use gpui::{
    AnyElement, div, FontWeight, HighlightStyle, ImageSource, img, prelude::*, px, RenderImage,
    rgb, SharedString, StyledText,
};
use objc2::{rc::Retained, AllocAnyThread, Encode, Encoding, MainThreadMarker, MainThreadOnly};
use objc2_av_foundation::{AVPlayer, AVPlayerItem, AVPlayerItemStatus};
use objc2_av_kit::{AVPlayerView, AVPlayerViewControlsStyle};
use objc2_app_kit::{NSBitmapImageRep, NSDeviceRGBColorSpace, NSGraphicsContext, NSPDFImageRep};
use objc2_foundation::{NSData, NSString, NSURL};

use crate::fs_listing::{Fingerprint, Lru};
use crate::fs_ops::{is_image, is_pdf};
use crate::macos::{icon_element_sized, render_image_from_rgba};
use crate::i18n;
use crate::model::{format_date, format_size, kind_display_label};
use crate::theme::{Theme, theme};

const IMAGE_CACHE_BYTES: usize = 32 * 1024 * 1024;
const PREVIEW_ENTRIES: usize = 16;
const PDF_META_ENTRIES: usize = 128;

type Thumbnail = Option<Arc<RenderImage>>;

/// Small byte- and entry-bounded LRU, oldest first. All removals transfer
/// ownership to the caller so it can also release the GPUI atlas entries.
struct PreviewCache<K, V> {
    entries: Vec<(K, V, usize)>,
    capacity: usize,
    bytes: usize,
}

impl<K: Eq, V> PreviewCache<K, V> {
    const fn new(capacity: usize) -> Self {
        Self { entries: Vec::new(), capacity, bytes: 0 }
    }

    fn remove(&mut self, index: usize) -> V {
        let (_, value, cost) = self.entries.remove(index);
        self.bytes -= cost;
        value
    }

    fn insert(&mut self, key: K, value: V, cost: usize) -> Vec<V> {
        let mut evicted = Vec::new();
        if let Some(i) = self.entries.iter().position(|(k, _, _)| *k == key) {
            evicted.push(self.remove(i));
        }
        if cost > IMAGE_CACHE_BYTES {
            evicted.push(value);
            return evicted;
        }
        while self.entries.len() >= self.capacity || self.bytes + cost > IMAGE_CACHE_BYTES {
            evicted.push(self.remove(0));
        }
        self.bytes += cost;
        self.entries.push((key, value, cost));
        evicted
    }

    fn get(&mut self, matches: impl Fn(&K, &V) -> bool) -> Option<&V> {
        let i = self.entries.iter().position(|(k, v, _)| matches(k, v))?;
        let hit = self.entries.remove(i);
        self.entries.push(hit);
        Some(&self.entries.last().unwrap().1)
    }

    fn drain(&mut self) -> impl Iterator<Item = V> + '_ {
        self.bytes = 0;
        self.entries.drain(..).map(|(_, v, _)| v)
    }
}

fn image_bytes(image: &RenderImage) -> usize {
    (0..image.frame_count()).filter_map(|i| image.as_bytes(i)).map(<[u8]>::len).sum()
}

pub(crate) fn drop_images(images: impl IntoIterator<Item = Arc<RenderImage>>, cx: &mut gpui::App) {
    let images: Vec<_> = images.into_iter().collect();
    if !images.is_empty() {
        // Window updates temporarily remove that window from App.windows.
        // Defer until it is back so drop_image reaches every sprite atlas.
        cx.defer(move |cx| {
            for image in images {
                cx.drop_image(image, None);
            }
        });
    }
}

thread_local! {
    static PREVIEW_CACHE: RefCell<PreviewCache<PathBuf, Thumbnail>> =
        const { RefCell::new(PreviewCache::new(PREVIEW_ENTRIES)) };
    pub(crate) static INFO_CACHE: RefCell<Lru<PathBuf, (Option<Fingerprint>, FileInfo)>> =
        RefCell::new(Lru::new(256));
    static PDF_PAGE_CACHE: RefCell<PreviewCache<(PathBuf, usize), Thumbnail>> =
        const { RefCell::new(PreviewCache::new(12)) };
    pub(crate) static PDF_COUNT_CACHE: RefCell<Lru<PathBuf, usize>> =
        RefCell::new(Lru::new(PDF_META_ENTRIES));
}

pub(crate) fn lookup_preview(path: &Path) -> Option<Thumbnail> {
    PREVIEW_CACHE.with(|c| c.borrow_mut().get(|p, _| p == path).cloned())
}

pub(crate) fn insert_gallery_preview(path: PathBuf, img: Thumbnail) -> Vec<Arc<RenderImage>> {
    let cost = img.as_deref().map_or(0, image_bytes);
    PREVIEW_CACHE.with(|c| c.borrow_mut().insert(path, img, cost)).into_iter().flatten().collect()
}

pub(crate) fn remove_gallery_preview(path: &Path) -> Thumbnail {
    PREVIEW_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        let i = c.entries.iter().position(|(p, _, _)| p == path)?;
        c.remove(i)
    })
}

pub(crate) fn clear_gallery_previews(cx: &mut gpui::App) {
    PREVIEW_CACHE.with(|c| drop_images(c.borrow_mut().drain().flatten(), cx));
}

pub(crate) fn lookup_pdf_page(path: &Path, page: usize) -> Option<Thumbnail> {
    PDF_PAGE_CACHE.with(|c| c.borrow_mut().get(|(p, n), _| p == path && *n == page).cloned())
}

pub(crate) fn lookup_pdf_count(path: &Path) -> Option<usize> {
    PDF_COUNT_CACHE.with(|c| c.borrow_mut().get(path).copied())
}

pub(crate) fn insert_pdf_page(path: PathBuf, page: usize, img: Thumbnail) -> Vec<Arc<RenderImage>> {
    let cost = img.as_deref().map_or(0, image_bytes);
    PDF_PAGE_CACHE.with(|c| c.borrow_mut().insert((path, page), img, cost)).into_iter().flatten().collect()
}

/// Rasterize one page of a PDF via AppKit's `NSPDFImageRep`, off the render
/// thread. Returns the page image and the document's page count.
pub(crate) fn render_pdf_page(path: &Path, page: usize) -> Option<(Arc<RenderImage>, usize)> {
    use objc2_foundation::{NSPoint, NSRect, NSSize};

    let url = NSURL::from_file_path(path)?;
    let data = NSData::dataWithContentsOfURL_options_error(
        &url, objc2_foundation::NSDataReadingOptions::MappedIfSafe,
    ).ok()?;
    let rep = NSPDFImageRep::imageRepWithData(&data)?;
    let count = rep.pageCount().max(1) as usize;
    rep.setCurrentPage(page.min(count - 1) as isize);

    let size = rep.size();
    if size.width < 1.0 || size.height < 1.0 {
        return None;
    }
    // ~800px on the long edge: crisp at the inspector's 288px (incl. retina)
    // without ballooning the page cache.
    let scale = (800.0 / size.width.max(size.height)).min(4.0);
    let (w, h) = (
        (size.width * scale).round().max(1.0) as isize,
        (size.height * scale).round().max(1.0) as isize,
    );

    let bmp = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            w,
            h,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            0,
            0,
        )
    }?;
    let ctx = NSGraphicsContext::graphicsContextWithBitmapImageRep(&bmp)?;
    NSGraphicsContext::saveGraphicsState_class();
    NSGraphicsContext::setCurrentContext(Some(&ctx));
    let dst = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w as f64, h as f64));
    let ok = rep.drawInRect(dst);
    NSGraphicsContext::restoreGraphicsState_class();
    if !ok {
        return None;
    }

    let tiff = bmp.TIFFRepresentation()?;
    if tiff.is_empty() {
        return None;
    }
    let decoded = image::load_from_memory(&tiff.to_vec()).ok()?;
    Some((render_image_from_rgba(decoded.to_rgba8()), count))
}

pub(crate) fn lookup_info(path: &Path) -> Option<FileInfo> {
    INFO_CACHE.with(|c| c.borrow_mut().get(path).map(|(_, info)| info.clone()))
}

/// Deterministic local temp path for previewing a remote file. Keeps the
/// original file name (so the extension drives QuickLook/PDF rendering) and
/// hashes the full remote path so distinct files never collide.
pub(crate) fn remote_preview_temp(remote: &Path) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    remote.to_string_lossy().hash(&mut h);
    let name = remote
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    std::env::temp_dir()
        .join("folio-remote-preview")
        .join(format!("{:016x}-{name}", h.finish()))
}

/// Generate a preview image for any file via macOS QuickLook
/// (`QLThumbnailGenerator`), then decode it into a GPUI `RenderImage`. Runs off
/// the render thread; blocks it until QuickLook answers.
pub(crate) fn build_preview(path: &Path) -> Option<Arc<RenderImage>> {
    // In-process QuickLook (no qlmanage spawn, no shared temp file).
    ql_thumbnail(path, 1200.0)
}

// ----- preview pane: content model, builders, bounded cache ----------------
//
// The pane shows a real preview for the focused item: a QuickLook thumbnail
// for images / video / Office docs, syntax-highlighted text and code, rendered
// Markdown, a CSV table, a folder's or archive's contents. Content is built
// off the main thread (debounced, stale requests dropped — see
// `request_preview`) and kept in a small LRU keyed by path and validated by
// (mtime, size), so an edited file never shows a stale preview. Limits follow
// Strata's: text is read up to 1 MiB, highlighting stops on big files.

/// One line of a text preview: its text plus colored byte ranges.
pub(crate) struct PreviewLine {
    pub(crate) text: SharedString,
    pub(crate) spans: Vec<(std::ops::Range<usize>, u32)>,
}

/// Inline styling inside a Markdown block.
#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) struct MdStyle {
    bold: bool,
    italic: bool,
    code: bool,
    link: bool,
}

/// A run of Markdown inline text with styled ranges.
#[derive(Default)]
pub(crate) struct MdText {
    pub(crate) text: String,
    pub(crate) spans: Vec<(std::ops::Range<usize>, MdStyle)>,
}

pub(crate) enum MdBlock {
    Heading(u8, MdText),
    Para(MdText),
    /// List item: nesting depth, ordered number (if any), text.
    Item(u8, Option<u64>, MdText),
    Quote(MdText),
    Code(String),
    Rule,
}

/// What the preview pane shows for one item.
pub(crate) enum PreviewContent {
    Image(Arc<RenderImage>),
    Text { lines: Vec<PreviewLine>, truncated: bool },
    Markdown(Vec<MdBlock>),
    Table { rows: Vec<Vec<String>>, truncated: bool },
    /// A folder or archive listing: total entries and the first few
    /// (name, is_dir).
    Listing { total: usize, items: Vec<(String, bool)>, archive: bool },
    /// Video / audio: poster frame or artwork, whether AVFoundation can play
    /// it, and Spotlight details (duration, codecs, …).
    Media { poster: Option<Arc<RenderImage>>, video: bool, playable: bool, details: Vec<(MediaField, String)> },
    /// Nothing better than the icon (unknown binary, unreadable, …).
    Nothing,
}

impl PreviewContent {
    fn image(&self) -> Option<&Arc<RenderImage>> {
        match self {
            Self::Image(img) | Self::Media { poster: Some(img), .. } => Some(img),
            _ => None,
        }
    }

    /// Rough memory cost, for the cache budget.
    fn cost(&self) -> usize {
        match self {
            PreviewContent::Image(img) => image_bytes(img),
            PreviewContent::Text { lines, .. } => lines.iter().map(|l| l.text.len() + l.spans.len() * 24 + 48).sum(),
            PreviewContent::Markdown(b) => b.len() * 256,
            PreviewContent::Table { rows, .. } => rows.iter().flatten().map(|c| c.len() + 24).sum(),
            PreviewContent::Listing { items, .. } => items.iter().map(|(n, _)| n.len() + 32).sum(),
            PreviewContent::Media { poster, .. } => poster.as_deref().map_or(0, image_bytes),
            PreviewContent::Nothing => 0,
        }
    }
}

/// The inspector's default width (double-click its edge to restore).
pub(crate) const PREVIEW_W_DEFAULT: f32 = 380.0;

/// Text is read up to this many bytes; past it the preview says "truncated".
const PREVIEW_TEXT_MAX: usize = 1024 * 1024;
const PREVIEW_TEXT_MAX_LINES: usize = 20_000;
/// Above these, text is shown plain (highlighting a huge file costs too much).
const PREVIEW_HIGHLIGHT_MAX: usize = 256 * 1024;
const PREVIEW_HIGHLIGHT_MAX_LINES: usize = 4_000;
/// Longest side of an image preview, in pixels.
const PREVIEW_IMAGE_PX: f64 = 1280.0;

/// Build the preview for `path` (blocking; call off the main thread). `dark`
/// picks the syntax-highlighting palette.
pub(crate) fn build_preview_content(path: &Path, dark: bool) -> PreviewContent {
    let Ok(md) = fs::metadata(path) else { return PreviewContent::Nothing };
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if md.is_dir() {
        if crate::fs_listing::is_macos_package(path) {
            return ql_thumbnail(path, PREVIEW_IMAGE_PX).map(PreviewContent::Image).unwrap_or(PreviewContent::Nothing);
        }
        return folder_listing(path);
    }
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    if let Some(listing) = archive_listing(path, &name) {
        return listing;
    }
    if let Some(video) = media_kind(path) {
        return build_media_preview(path, video);
    }
    match ext.as_str() {
        "md" | "markdown" | "mdown" | "mkd" => {
            if let Some(text) = read_text_prefix(path).map(|(t, _)| t) {
                return PreviewContent::Markdown(parse_markdown(&text));
            }
        }
        "csv" | "tsv" => {
            if let Some((text, truncated)) = read_text_prefix(path) {
                let sep = if ext == "tsv" { '\t' } else { ',' };
                let (rows, cut) = parse_delimited(&text, sep, 500, 40);
                return PreviewContent::Table { rows, truncated: truncated || cut };
            }
        }
        _ => {}
    }
    // Media and documents QuickLook renders better than we could.
    let ql_first = is_image(path)
        || is_pdf(path)
        || matches!(
            ext.as_str(),
            "mov" | "mp4" | "m4v" | "avi" | "mkv" | "webm" | "mp3" | "m4a" | "aac" | "wav" | "flac" | "aiff"
                | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "pages" | "numbers" | "key"
                | "rtf" | "rtfd" | "psd" | "ai" | "eps" | "svg" | "heic" | "heif" | "dng" | "cr2" | "cr3"
                | "nef" | "arw" | "raf" | "orf" | "usdz" | "obj" | "stl" | "ttf" | "otf" | "epub"
        );
    if !ql_first {
        if let Some((text, truncated)) = read_text_prefix(path) {
            return PreviewContent::Text { lines: highlight_text(&text, &ext, &name, dark), truncated };
        }
    }
    ql_thumbnail(path, PREVIEW_IMAGE_PX).map(PreviewContent::Image).unwrap_or(PreviewContent::Nothing)
}

/// Read up to `PREVIEW_TEXT_MAX` bytes as text, or `None` if the file looks
/// binary. Decodes UTF-8 (lossy) and UTF-16 with a byte-order mark. Returns
/// the text and whether it was truncated.
pub(crate) fn read_text_prefix(path: &Path) -> Option<(String, bool)> {
    use std::io::Read;
    let mut f = fs::File::open(path).ok()?;
    let mut buf = Vec::with_capacity(64 * 1024);
    f.by_ref().take(PREVIEW_TEXT_MAX as u64 + 1).read_to_end(&mut buf).ok()?;
    let truncated = buf.len() > PREVIEW_TEXT_MAX;
    buf.truncate(PREVIEW_TEXT_MAX);
    let utf16 = |be: bool| {
        let (pairs, _) = buf[2..].as_chunks::<2>();
        let decode = if be { u16::from_be_bytes } else { u16::from_le_bytes };
        let units: Vec<u16> = pairs.iter().copied().map(decode).collect();
        String::from_utf16_lossy(&units)
    };
    let text = match buf.as_slice() {
        [0xFF, 0xFE, ..] => utf16(false),
        [0xFE, 0xFF, ..] => utf16(true),
        _ => {
            // A NUL in the first 8 KiB, or mostly-invalid UTF-8, means binary.
            let sample = &buf[..buf.len().min(8192)];
            if sample.contains(&0) {
                return None;
            }
            let lossy = String::from_utf8_lossy(&buf).into_owned();
            let bad = lossy.chars().take(8192).filter(|&c| c == '\u{FFFD}').count();
            if bad > 32 {
                return None;
            }
            lossy
        }
    };
    Some((text, truncated))
}

/// Split text into preview lines, syntax-highlighted when the file is small
/// enough and syntect knows the language.
fn highlight_text(text: &str, ext: &str, name: &str, dark: bool) -> Vec<PreviewLine> {
    use syntect::easy::HighlightLines;
    use syntect::highlighting::ThemeSet;
    use syntect::parsing::SyntaxSet;
    use syntect::util::LinesWithEndings;
    static SYNTAXES: OnceLock<SyntaxSet> = OnceLock::new();
    static THEMES: OnceLock<ThemeSet> = OnceLock::new();

    let plain = |t: &str| PreviewLine { text: SharedString::from(t.trim_end_matches(['\r', '\n']).replace('\t', "    ")), spans: Vec::new() };
    let line_count = text.lines().count();
    let small = text.len() <= PREVIEW_HIGHLIGHT_MAX && line_count <= PREVIEW_HIGHLIGHT_MAX_LINES;
    let ss = SYNTAXES.get_or_init(SyntaxSet::load_defaults_newlines);
    let syntax = if small {
        ss.find_syntax_by_extension(ext)
            .or_else(|| ss.find_syntax_by_token(name))
            .or_else(|| text.lines().next().and_then(|l| ss.find_syntax_by_first_line(l)))
            .filter(|s| s.name != "Plain Text")
    } else {
        None
    };
    let Some(syntax) = syntax else {
        return text.lines().take(PREVIEW_TEXT_MAX_LINES).map(plain).collect();
    };
    let ts = THEMES.get_or_init(ThemeSet::load_defaults);
    let theme = &ts.themes[if dark { "base16-ocean.dark" } else { "InspiredGitHub" }];
    let mut h = HighlightLines::new(syntax, theme);
    let mut out = Vec::with_capacity(line_count.min(PREVIEW_TEXT_MAX_LINES));
    for line in LinesWithEndings::from(text).take(PREVIEW_TEXT_MAX_LINES) {
        let Ok(ranges) = h.highlight_line(line, ss) else {
            out.push(plain(line));
            continue;
        };
        let mut s = String::with_capacity(line.len());
        let mut spans = Vec::new();
        for (style, piece) in ranges {
            let piece = piece.trim_end_matches(['\r', '\n']).replace('\t', "    ");
            if piece.is_empty() {
                continue;
            }
            let start = s.len();
            s.push_str(&piece);
            let c = style.foreground;
            spans.push((start..s.len(), (u32::from(c.r) << 16) | (u32::from(c.g) << 8) | u32::from(c.b)));
        }
        out.push(PreviewLine { text: SharedString::from(s), spans });
    }
    out
}

/// Minimal Markdown → blocks (headings, paragraphs, lists, quotes, code,
/// rules) with bold / italic / code / link inline styles.
fn parse_markdown(src: &str) -> Vec<MdBlock> {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};
    let mut blocks = Vec::new();
    let mut cur = MdText::default();
    let mut style = MdStyle::default();
    // (ordered next number, nesting) per open list.
    let mut lists: Vec<Option<u64>> = Vec::new();
    let mut heading: Option<u8> = None;
    let mut quote = 0usize;
    let mut code: Option<String> = None;
    let mut item_num: Option<Option<u64>> = None;

    let flush = |cur: &mut MdText, blocks: &mut Vec<MdBlock>, heading: Option<u8>, quote: usize, item: &mut Option<Option<u64>>, depth: usize| {
        if cur.text.trim().is_empty() {
            *cur = MdText::default();
            return;
        }
        let t = std::mem::take(cur);
        blocks.push(if let Some(lvl) = heading {
            MdBlock::Heading(lvl, t)
        } else if let Some(num) = item.take() {
            MdBlock::Item(depth.saturating_sub(1) as u8, num, t)
        } else if quote > 0 {
            MdBlock::Quote(t)
        } else {
            MdBlock::Para(t)
        });
    };
    for ev in Parser::new(src) {
        if blocks.len() > 2000 {
            break;
        }
        match ev {
            Event::Start(Tag::Heading { level, .. }) => heading = Some(level as u8),
            Event::End(TagEnd::Heading(_)) => {
                flush(&mut cur, &mut blocks, heading, quote, &mut item_num, lists.len());
                heading = None;
            }
            Event::Start(Tag::BlockQuote(_)) => quote += 1,
            Event::End(TagEnd::BlockQuote(_)) => {
                flush(&mut cur, &mut blocks, heading, quote, &mut item_num, lists.len());
                quote = quote.saturating_sub(1);
            }
            Event::Start(Tag::List(start)) => {
                flush(&mut cur, &mut blocks, heading, quote, &mut item_num, lists.len());
                lists.push(start);
            }
            Event::End(TagEnd::List(_)) => {
                lists.pop();
            }
            Event::Start(Tag::Item) => {
                flush(&mut cur, &mut blocks, heading, quote, &mut item_num, lists.len());
                let num = lists.last_mut().and_then(|n| {
                    let v = *n;
                    if let Some(x) = n.as_mut() {
                        *x += 1;
                    }
                    v
                });
                item_num = Some(num);
            }
            Event::End(TagEnd::Item) | Event::End(TagEnd::Paragraph) => {
                flush(&mut cur, &mut blocks, heading, quote, &mut item_num, lists.len());
            }
            Event::Start(Tag::CodeBlock(_)) => code = Some(String::new()),
            Event::End(TagEnd::CodeBlock) => {
                if let Some(c) = code.take() {
                    blocks.push(MdBlock::Code(c.trim_end().to_string()));
                }
            }
            Event::Start(Tag::Strong) => style.bold = true,
            Event::End(TagEnd::Strong) => style.bold = false,
            Event::Start(Tag::Emphasis) => style.italic = true,
            Event::End(TagEnd::Emphasis) => style.italic = false,
            Event::Start(Tag::Link { .. }) => style.link = true,
            Event::End(TagEnd::Link) => style.link = false,
            Event::Text(t) | Event::Html(t) | Event::InlineHtml(t) => {
                if let Some(c) = code.as_mut() {
                    c.push_str(&t);
                } else {
                    let start = cur.text.len();
                    cur.text.push_str(&t);
                    if style != MdStyle::default() {
                        cur.spans.push((start..cur.text.len(), style));
                    }
                }
            }
            Event::Code(t) => {
                let start = cur.text.len();
                cur.text.push_str(&t);
                cur.spans.push((start..cur.text.len(), MdStyle { code: true, ..style }));
            }
            Event::SoftBreak => cur.text.push(' '),
            Event::HardBreak => cur.text.push('\n'),
            Event::Rule => blocks.push(MdBlock::Rule),
            Event::TaskListMarker(done) => cur.text.push_str(if done { "☑ " } else { "☐ " }),
            _ => {}
        }
    }
    flush(&mut cur, &mut blocks, heading, quote, &mut item_num, lists.len());
    blocks
}

/// Parse delimited text (CSV / TSV) with quoted fields. Returns at most
/// `max_rows` × `max_cols` cells and whether anything was cut.
fn parse_delimited(text: &str, sep: char, max_rows: usize, max_cols: usize) -> (Vec<Vec<String>>, bool) {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut cut = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            match c {
                '"' if chars.peek() == Some(&'"') => {
                    field.push('"');
                    chars.next();
                }
                '"' => quoted = false,
                _ => field.push(c),
            }
            continue;
        }
        match c {
            '"' if field.is_empty() => quoted = true,
            c if c == sep => row.push(std::mem::take(&mut field)),
            '\r' => {}
            '\n' => {
                row.push(std::mem::take(&mut field));
                if row.len() > max_cols {
                    row.truncate(max_cols);
                    cut = true;
                }
                rows.push(std::mem::take(&mut row));
                if rows.len() >= max_rows {
                    return (rows, chars.peek().is_some());
                }
            }
            _ => field.push(c),
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        row.truncate(max_cols);
        rows.push(row);
    }
    (rows, cut)
}

/// A folder's entry count and its first entries (folders first, natural-ish
/// name order). Hidden files are skipped like the listing does.
fn folder_listing(path: &Path) -> PreviewContent {
    let Ok(rd) = fs::read_dir(path) else { return PreviewContent::Nothing };
    let mut items: Vec<(String, bool)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (!name.starts_with('.')).then(|| (name, e.file_type().is_ok_and(|t| t.is_dir())))
        })
        .collect();
    let total = items.len();
    items.sort_by_cached_key(|(n, d)| (!*d, n.to_lowercase()));
    items.truncate(300);
    PreviewContent::Listing { total, items, archive: false }
}

/// Entries of a zip / tar archive via the system `zipinfo` / `tar` (fast,
/// no extraction). `None` when `name` isn't an archive we can list.
fn archive_listing(path: &Path, name: &str) -> Option<PreviewContent> {
    let tar = [".tar", ".tar.gz", ".tgz", ".tar.bz2", ".tbz", ".tbz2", ".tar.xz", ".txz"];
    let out = if name.ends_with(".zip") {
        Command::new("zipinfo").arg("-1").arg(path).output().ok()?
    } else if tar.iter().any(|s| name.ends_with(s)) {
        Command::new("tar").arg("-tf").arg(path).output().ok()?
    } else {
        return None;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let all: Vec<&str> = text.lines().filter(|l| !l.is_empty() && !l.starts_with("__MACOSX/")).collect();
    let total = all.len();
    let items = all
        .into_iter()
        .take(300)
        .map(|l| (l.trim_end_matches('/').to_string(), l.ends_with('/')))
        .collect();
    Some(PreviewContent::Listing { total, items, archive: true })
}

/// A QuickLook thumbnail of `path` no larger than `max_px` on its longest
/// side, generated in-process by QLThumbnailGenerator (images, video poster
/// frames, PDFs, Office/iWork docs, fonts, 3D…). Blocks the calling (worker)
/// thread until QuickLook answers, at most a few seconds.
pub(crate) fn ql_thumbnail(path: &Path, max_px: f64) -> Option<Arc<RenderImage>> {
    use objc2_quick_look_thumbnailing::{
        QLThumbnailGenerationRequest, QLThumbnailGenerationRequestRepresentationTypes, QLThumbnailGenerator,
        QLThumbnailRepresentation,
    };
    let url = NSURL::fileURLWithPath(&NSString::from_str(path.to_str()?));
    let size = objc2_foundation::NSSize { width: max_px / 2.0, height: max_px / 2.0 };
    let (tx, rx) = std::sync::mpsc::channel::<Option<(Vec<u8>, u32, u32)>>();
    let tx = Mutex::new(Some(tx));
    let handler = block2::RcBlock::new(move |rep: *mut QLThumbnailRepresentation, _err: *mut objc2_foundation::NSError| {
        // Called once on a QuickLook queue: rasterize there, hand back pixels.
        let pixels = unsafe { rep.as_ref() }.and_then(|rep| {
            let cg = unsafe { rep.CGImage() };
            cgimage_bgra(&*cg as *const _ as *const std::ffi::c_void)
        });
        if let Some(tx) = tx.lock().ok().and_then(|mut t| t.take()) {
            let _ = tx.send(pixels);
        }
    });
    unsafe {
        let req = QLThumbnailGenerationRequest::initWithFileAtURL_size_scale_representationTypes(
            QLThumbnailGenerationRequest::alloc(),
            &url,
            size,
            2.0,
            QLThumbnailGenerationRequestRepresentationTypes::Thumbnail,
        );
        let gen = QLThumbnailGenerator::sharedGenerator();
        gen.generateBestRepresentationForRequest_completionHandler(&req, &handler);
        match rx.recv_timeout(Duration::from_secs(8)) {
            Ok(Some((bgra, w, h))) => {
                let buffer = image::RgbaImage::from_raw(w, h, bgra)?;
                Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
            }
            Ok(None) => None,
            Err(_) => {
                gen.cancelRequest(&req);
                None
            }
        }
    }
}

/// Rasterize a CGImage into premultiplied BGRA bytes (what gpui's
/// `RenderImage` expects). Thread-safe: a private bitmap context, no AppKit.
fn cgimage_bgra(img: *const std::ffi::c_void) -> Option<(Vec<u8>, u32, u32)> {
    if img.is_null() {
        return None;
    }
    unsafe {
        let (w, h) = (CGImageGetWidth(img), CGImageGetHeight(img));
        if w == 0 || h == 0 || w > 8192 || h > 8192 {
            return None;
        }
        let mut buf = vec![0u8; w * h * 4];
        let cs = CGColorSpaceCreateDeviceRGB();
        let ctx = CGBitmapContextCreate(buf.as_mut_ptr().cast(), w, h, 8, w * 4, cs, BGRA);
        CGColorSpaceRelease(cs);
        if ctx.is_null() {
            return None;
        }
        CGContextDrawImage(ctx, CgRect { x: 0.0, y: 0.0, w: w as f64, h: h as f64 }, img);
        CGContextRelease(ctx);
        Some((buf, w as u32, h as u32))
    }
}

thread_local! {
    static PREVIEW_LRU: RefCell<PreviewCache<PathBuf, ((Option<SystemTime>, u64), Arc<PreviewContent>)>> =
        const { RefCell::new(PreviewCache::new(PREVIEW_ENTRIES)) };
}

/// (mtime, size) — what a cached preview must still match to be reused.
pub(crate) fn preview_stamp(path: &Path) -> (Option<SystemTime>, u64) {
    fs::metadata(path).map(|m| (m.modified().ok(), m.len())).unwrap_or((None, 0))
}

/// A cached preview for `path`, if one exists and the file hasn't changed.
pub(crate) fn cached_preview(path: &Path) -> Option<Arc<PreviewContent>> {
    let stamp = preview_stamp(path);
    PREVIEW_LRU.with(|c| {
        c.borrow_mut().get(|p, (s, _)| p == path && *s == stamp).map(|(_, content)| content.clone())
    })
}

pub(crate) fn cache_preview(path: PathBuf, stamp: (Option<SystemTime>, u64), content: Arc<PreviewContent>) -> Vec<Arc<RenderImage>> {
    let cost = content.cost();
    PREVIEW_LRU.with(|c| c.borrow_mut().insert(path, (stamp, content), cost))
        .into_iter().filter_map(|(_, c)| c.image().cloned()).collect()
}

// ----- PDF continuous view: Core Graphics page rendering + bounded cache ---

/// A PDF's page count and its first page's size in points (pages are laid out
/// at that aspect; nearly every PDF is uniform).
#[derive(Clone, Copy)]
pub(crate) struct PdfMeta {
    pub(crate) count: usize,
    pub(crate) w: f64,
    pub(crate) h: f64,
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGImageGetWidth(img: *const std::ffi::c_void) -> usize;
    fn CGImageGetHeight(img: *const std::ffi::c_void) -> usize;
    fn CGContextDrawImage(ctx: *mut std::ffi::c_void, rect: CgRect, img: *const std::ffi::c_void);
    fn CGPDFDocumentCreateWithURL(url: *const std::ffi::c_void) -> *mut std::ffi::c_void;
    fn CGPDFDocumentRelease(doc: *mut std::ffi::c_void);
    fn CGPDFDocumentGetNumberOfPages(doc: *mut std::ffi::c_void) -> usize;
    fn CGPDFDocumentGetPage(doc: *mut std::ffi::c_void, page: usize) -> *mut std::ffi::c_void;
    fn CGPDFPageGetBoxRect(page: *mut std::ffi::c_void, rect_box: i32) -> CgRect;
    fn CGPDFPageGetRotationAngle(page: *mut std::ffi::c_void) -> i32;
    fn CGColorSpaceCreateDeviceRGB() -> *mut std::ffi::c_void;
    fn CGColorSpaceRelease(cs: *mut std::ffi::c_void);
    fn CGBitmapContextCreate(
        data: *mut std::ffi::c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: *mut std::ffi::c_void,
        bitmap_info: u32,
    ) -> *mut std::ffi::c_void;
    fn CGContextRelease(ctx: *mut std::ffi::c_void);
    fn CGContextSetRGBFillColor(ctx: *mut std::ffi::c_void, r: f64, g: f64, b: f64, a: f64);
    fn CGContextFillRect(ctx: *mut std::ffi::c_void, rect: CgRect);
    fn CGContextScaleCTM(ctx: *mut std::ffi::c_void, sx: f64, sy: f64);
    fn CGContextTranslateCTM(ctx: *mut std::ffi::c_void, tx: f64, ty: f64);
    fn CGContextRotateCTM(ctx: *mut std::ffi::c_void, angle: f64);
    fn CGContextDrawPDFPage(ctx: *mut std::ffi::c_void, page: *mut std::ffi::c_void);
}

// kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little.
const BGRA: u32 = 2 | (2 << 12);

#[repr(C)]
#[derive(Clone, Copy)]
struct CgRect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

/// Open a PDF with Core Graphics (memory-mapped; cheap). Null on failure.
fn cg_pdf_open(path: &Path) -> *mut std::ffi::c_void {
    let Some(s) = path.to_str() else { return std::ptr::null_mut() };
    let url = NSURL::fileURLWithPath(&NSString::from_str(s));
    // NSURL is toll-free bridged to CFURLRef.
    unsafe { CGPDFDocumentCreateWithURL(&*url as *const NSURL as *const std::ffi::c_void) }
}

/// A page's visible size in points, honoring its rotation.
fn cg_page_size(page: *mut std::ffi::c_void) -> (f64, f64) {
    const CROP_BOX: i32 = 1;
    let r = unsafe { CGPDFPageGetBoxRect(page, CROP_BOX) };
    let rot = unsafe { CGPDFPageGetRotationAngle(page) }.rem_euclid(360);
    if rot == 90 || rot == 270 { (r.h, r.w) } else { (r.w, r.h) }
}

pub(crate) fn pdf_meta(path: &Path) -> Option<PdfMeta> {
    let doc = cg_pdf_open(path);
    if doc.is_null() {
        return None;
    }
    unsafe {
        let count = CGPDFDocumentGetNumberOfPages(doc);
        let page = CGPDFDocumentGetPage(doc, 1);
        let meta = (!page.is_null() && count > 0).then(|| {
            let (w, h) = cg_page_size(page);
            PdfMeta { count, w: w.max(1.0), h: h.max(1.0) }
        });
        CGPDFDocumentRelease(doc);
        meta
    }
}

/// Render page `page` (0-based) `px_w` pixels wide on white, straight into
/// BGRA — no AppKit, no TIFF round-trip, safe on a worker thread.
pub(crate) fn render_pdf_page_cg(path: &Path, page: usize, px_w: u32) -> Option<Arc<RenderImage>> {
    const CROP_BOX: i32 = 1;
    let doc = cg_pdf_open(path);
    if doc.is_null() {
        return None;
    }
    let result = unsafe {
        let pg = CGPDFDocumentGetPage(doc, page + 1);
        if pg.is_null() {
            CGPDFDocumentRelease(doc);
            return None;
        }
        let (pw, ph) = cg_page_size(pg);
        // Allow two zoomed pages to coexist while scrolling. Scale the bitmap
        // before allocating so even unusually tall pages fit the cache.
        let max_pixels = (IMAGE_CACHE_BYTES / 2 / 4) as f64;
        let scale = (f64::from(px_w) / pw.max(1.0))
            .min((max_pixels / (pw.max(1.0) * ph.max(1.0))).sqrt())
            .min(12_000.0 / ph.max(1.0));
        let w = (pw * scale).floor().max(1.0) as usize;
        let h = (ph * scale).floor().max(1.0) as usize;
        let mut buf = vec![0u8; w * h * 4];
        let cs = CGColorSpaceCreateDeviceRGB();
        let ctx = CGBitmapContextCreate(buf.as_mut_ptr().cast(), w, h, 8, w * 4, cs, BGRA);
        CGColorSpaceRelease(cs);
        if ctx.is_null() {
            CGPDFDocumentRelease(doc);
            return None;
        }
        CGContextSetRGBFillColor(ctx, 1.0, 1.0, 1.0, 1.0);
        CGContextFillRect(ctx, CgRect { x: 0.0, y: 0.0, w: w as f64, h: h as f64 });
        CGContextScaleCTM(ctx, scale, scale);
        // Map the page's crop box (with rotation) onto the bitmap.
        let r = CGPDFPageGetBoxRect(pg, CROP_BOX);
        let rot = CGPDFPageGetRotationAngle(pg).rem_euclid(360);
        match rot {
            90 => {
                CGContextTranslateCTM(ctx, 0.0, ph);
                CGContextRotateCTM(ctx, -std::f64::consts::FRAC_PI_2);
            }
            180 => {
                CGContextTranslateCTM(ctx, pw, ph);
                CGContextRotateCTM(ctx, std::f64::consts::PI);
            }
            270 => {
                CGContextTranslateCTM(ctx, pw, 0.0);
                CGContextRotateCTM(ctx, std::f64::consts::FRAC_PI_2);
            }
            _ => {}
        }
        CGContextTranslateCTM(ctx, -r.x, -r.y);
        CGContextDrawPDFPage(ctx, pg);
        CGContextRelease(ctx);
        CGPDFDocumentRelease(doc);
        image::RgbaImage::from_raw(w as u32, h as u32, buf)
    };
    result.map(|b| Arc::new(RenderImage::new(vec![image::Frame::new(b)])))
}

/// Pixel widths pages are rendered at; the view picks the smallest that's
/// sharp for its zoom (×2 for Retina), so zooming re-renders only when needed.
const PDF_WIDTHS: [u32; 5] = [700, 1000, 1400, 2000, 2800];

pub(crate) fn pdf_width_bucket(display_w: f32) -> u32 {
    let need = (display_w * 2.0) as u32;
    PDF_WIDTHS.iter().copied().find(|w| *w >= need).unwrap_or(PDF_WIDTHS[PDF_WIDTHS.len() - 1])
}

thread_local! {
    pub(crate) static PDF_META: RefCell<Lru<PathBuf, (Option<SystemTime>, Option<PdfMeta>)>> = RefCell::new(Lru::new(PDF_META_ENTRIES));
    /// Rendered pages, most recent last: ((path, page, width), image).
    static PDF_PAGES: RefCell<PreviewCache<(PathBuf, usize, u32), Arc<RenderImage>>> = const { RefCell::new(PreviewCache::new(64)) };
    /// Pages being rendered right now (so each is requested once).
    pub(crate) static PDF_INFLIGHT: RefCell<HashSet<(PathBuf, usize, u32)>> = RefCell::new(HashSet::new());
}

pub(crate) fn cached_pdf_meta(path: &Path) -> Option<Option<PdfMeta>> {
    let mtime = fs::metadata(path).ok().and_then(|m| m.modified().ok());
    PDF_META.with(|m| m.borrow_mut().get(path).filter(|(t, _)| *t == mtime).map(|(_, v)| *v))
}

/// A rendered page at `width`, or the nearest other width already rendered
/// (shown while the sharp one renders, so zooming never flashes blank).
pub(crate) fn cached_pdf_page(path: &Path, page: usize, width: u32) -> (Option<Arc<RenderImage>>, bool) {
    PDF_PAGES.with(|c| {
        let mut c = c.borrow_mut();
        if let Some(img) = c.get(|(p, n, w), _| p == path && *n == page && *w == width) {
            return (Some(img.clone()), true);
        }
        let near = c.entries.iter()
            .filter(|((p, n, _), _, _)| p == path && *n == page)
            .min_by_key(|((_, _, w), _, _)| w.abs_diff(width))
            .map(|(_, img, _)| img.clone());
        (near, false)
    })
}

pub(crate) fn cache_pdf_page(key: (PathBuf, usize, u32), img: Arc<RenderImage>) -> Vec<Arc<RenderImage>> {
    let cost = image_bytes(&img);
    PDF_PAGES.with(|c| c.borrow_mut().insert(key, img, cost))
}

pub(crate) fn clear_inspector_previews(cx: &mut gpui::App) {
    PREVIEW_LRU.with(|c| drop_images(c.borrow_mut().drain().filter_map(|(_, c)| c.image().cloned()), cx));
    PDF_PAGES.with(|c| drop_images(c.borrow_mut().drain(), cx));
    PDF_PAGE_CACHE.with(|c| drop_images(c.borrow_mut().drain().flatten(), cx));
}

thread_local! {
    /// Width of the PDF view as last painted (pages lay out to fit it).
    pub(crate) static PDF_VIEW_W: std::cell::Cell<f32> = const { std::cell::Cell::new(0.0) };
}

/// A rendered page filling its box.
pub(crate) fn img_el(handle: Arc<RenderImage>) -> AnyElement {
    img(ImageSource::Render(handle)).size_full().into_any_element()
}

// ----- media previews and playback -----

const VIDEO_EXTS: &[&str] = &["mov", "mp4", "m4v", "avi", "mkv", "webm", "3gp", "mts"];
const AUDIO_EXTS: &[&str] = &["mp3", "m4a", "aac", "wav", "flac", "aiff", "aif", "caf", "opus", "m4b", "alac"];
/// Containers AVFoundation can't play; they still get a poster frame.
const UNPLAYABLE_EXTS: &[&str] = &["mkv", "webm", "opus"];

/// Some(true) for video, Some(false) for audio, None otherwise.
pub(crate) fn media_kind(path: &Path) -> Option<bool> {
    let ext = path.extension()?.to_string_lossy().to_lowercase();
    if VIDEO_EXTS.contains(&ext.as_str()) {
        Some(true)
    } else if AUDIO_EXTS.contains(&ext.as_str()) {
        Some(false)
    } else {
        None
    }
}

/// Poster/artwork plus Spotlight metadata for a media file.
fn build_media_preview(path: &Path, video: bool) -> PreviewContent {
    let poster = ql_thumbnail(path, PREVIEW_IMAGE_PX);
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    PreviewContent::Media {
        poster,
        video,
        playable: !UNPLAYABLE_EXTS.contains(&ext.as_str()),
        details: media_details(path),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MediaField {
    Title,
    Artist,
    Album,
    Duration,
    Dimensions,
    Codecs,
    BitRate,
    SampleRate,
    Channels,
}

impl MediaField {
    pub(crate) fn label(self) -> &'static str {
        let strings = i18n::s();
        match self {
            Self::Title => strings.title,
            Self::Artist => strings.artist,
            Self::Album => strings.album,
            Self::Duration => strings.duration,
            Self::Dimensions => strings.dimensions,
            Self::Codecs => strings.codecs,
            Self::BitRate => strings.bit_rate,
            Self::SampleRate => strings.sample_rate,
            Self::Channels => strings.channels,
        }
    }
}

/// Duration, dimensions, codecs, bitrate, sample rate and tags from
/// Spotlight (`mdls`), as display pairs. Missing fields are skipped.
fn media_details(path: &Path) -> Vec<(MediaField, String)> {
    let keys = [
        "kMDItemTitle",
        "kMDItemAuthors",
        "kMDItemAlbum",
        "kMDItemDurationSeconds",
        "kMDItemPixelWidth",
        "kMDItemPixelHeight",
        "kMDItemCodecs",
        "kMDItemTotalBitRate",
        "kMDItemAudioSampleRate",
        "kMDItemAudioChannelCount",
    ];
    let mut cmd = Command::new("mdls");
    for k in keys {
        cmd.arg("-name").arg(k);
    }
    let Ok(out) = cmd.arg(path).output() else { return Vec::new() };
    let text = String::from_utf8_lossy(&out.stdout);
    // Values are `key = value` or `key = (\n "a",\n "b"\n)`.
    let mut vals: HashMap<String, String> = HashMap::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let Some((k, v)) = line.split_once(" = ") else { continue };
        let k = k.trim().to_string();
        let v = v.trim();
        let v = if v == "(" {
            let mut items = Vec::new();
            for l in lines.by_ref() {
                let l = l.trim();
                if l == ")" {
                    break;
                }
                items.push(l.trim_end_matches(',').trim_matches('"').to_string());
            }
            items.join(", ")
        } else {
            v.trim_matches('"').to_string()
        };
        if v != "(null)" && !v.is_empty() {
            vals.insert(k, v);
        }
    }
    let mut out = Vec::new();
    let mut push = |field: MediaField, v: Option<String>| {
        if let Some(v) = v {
            out.push((field, v));
        }
    };
    push(MediaField::Title, vals.get("kMDItemTitle").cloned());
    push(MediaField::Artist, vals.get("kMDItemAuthors").cloned());
    push(MediaField::Album, vals.get("kMDItemAlbum").cloned());
    push(
        MediaField::Duration,
        vals.get("kMDItemDurationSeconds").and_then(|s| s.parse::<f64>().ok()).map(format_duration),
    );
    if let (Some(w), Some(h)) = (vals.get("kMDItemPixelWidth"), vals.get("kMDItemPixelHeight")) {
        push(MediaField::Dimensions, Some(format!("{w} × {h}")));
    }
    push(MediaField::Codecs, vals.get("kMDItemCodecs").cloned());
    push(
        MediaField::BitRate,
        vals.get("kMDItemTotalBitRate").and_then(|s| s.parse::<f64>().ok()).map(|b| format!("{:.0} kbps", b / 1000.0)),
    );
    push(
        MediaField::SampleRate,
        vals.get("kMDItemAudioSampleRate").and_then(|s| s.parse::<f64>().ok()).map(|r| format!("{:.1} kHz", r / 1000.0)),
    );
    push(
        MediaField::Channels,
        vals.get("kMDItemAudioChannelCount").cloned(),
    );
    out
}

/// 3725.4 → "1:02:05", 65 → "1:05".
pub(crate) fn format_duration(secs: f64) -> String {
    let s = secs.round() as u64;
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// CoreMedia's anonymous C struct. CMTime.h wraps it in `#pragma pack(push, 4)`.
#[repr(C, packed(4))]
#[derive(Clone, Copy)]
pub(crate) struct CMTime {
    pub(crate) value: i64,
    pub(crate) timescale: i32,
    pub(crate) flags: u32,
    pub(crate) epoch: i64,
}

// SAFETY: repr(C) and the four encodings match CMTime.h in field order and signedness.
unsafe impl Encode for CMTime {
    const ENCODING: Encoding =
        Encoding::Struct("?", &[i64::ENCODING, i32::ENCODING, u32::ENCODING, i64::ENCODING]);
}

impl CMTime {
    pub(crate) fn seconds(self) -> Option<f64> {
        const VALID: u32 = 1;
        const IMPLIED_VALUE: u32 = 4 | 8 | 16; // +/- infinity or indefinite
        (self.flags & (VALID | IMPLIED_VALUE) == VALID && self.timescale > 0)
            .then(|| self.value as f64 / f64::from(self.timescale))
    }

    pub(crate) fn duration_secs(self) -> Option<f64> {
        self.seconds().filter(|d| *d > 0.0)
    }

    pub(crate) fn position_secs(self, duration: Option<f64>) -> f64 {
        self.seconds().unwrap_or(0.0).clamp(0.0, duration.unwrap_or(f64::MAX))
    }

    pub(crate) fn seek_time(seconds: f64, duration: f64) -> Option<Self> {
        if !seconds.is_finite() || !duration.is_finite() || duration <= 0.0 {
            return None;
        }
        const TIMESCALE: i32 = 600;
        let scale = f64::from(TIMESCALE);
        let ticks = (seconds.clamp(0.0, duration) * scale).round();
        Some(Self {
            value: ticks.min((duration * scale).floor()) as i64,
            timescale: TIMESCALE,
            flags: 1,
            epoch: 0,
        })
    }
}

#[derive(Clone, Copy)]
pub(crate) enum MediaAction {
    PlayPause,
    ToggleMute,
    Seek(f64),
}

#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) struct MediaState {
    pub(crate) playing: bool,
    pub(crate) muted: bool,
    pub(crate) current_secs: f64,
    pub(crate) duration_secs: Option<f64>,
}

impl MediaState {
    pub(crate) fn scrub_target(self, ratio: f64) -> Option<f64> {
        self.duration_secs.filter(|_| ratio.is_finite()).map(|d| ratio.clamp(0.0, 1.0) * d)
    }

    pub(crate) fn near_end(self) -> bool {
        self.duration_secs.is_some_and(|d| d > 0.0 && self.current_secs >= d - 0.15)
    }
}

/// Owned by the Inspector. Only video installs a native view above GPUI.
pub(crate) struct MediaPlayback {
    pub(crate) path: PathBuf,
    player: Retained<AVPlayer>,
    view: Option<Retained<AVPlayerView>>,
    pub(crate) state: MediaState,
}

impl MediaPlayback {
    pub(crate) fn new(path: &Path, video: bool) -> Option<Self> {
        let url = NSURL::from_file_path(path)?;
        let mtm = MainThreadMarker::new()?;
        let player = unsafe { AVPlayer::playerWithURL(&url, mtm) };
        if video {
            unsafe {
                player.setMuted(true);
                player.play();
            }
        }
        let mut media = Self { path: path.to_owned(), player, view: None, state: MediaState::default() };
        media.sync();
        Some(media)
    }

    pub(crate) fn sync(&mut self) -> bool {
        let state = unsafe {
            let item = self.player.currentItem();
            let duration_secs = item.as_ref().and_then(|item| {
                let duration: CMTime = objc2::msg_send![item, duration];
                duration.duration_secs()
            });
            let current: CMTime = objc2::msg_send![&*self.player, currentTime];
            MediaState {
                playing: item.is_some() && self.player.rate() != 0.0,
                muted: self.player.isMuted(),
                current_secs: current.position_secs(duration_secs),
                duration_secs,
            }
        };
        let changed = self.state != state;
        self.state = state;
        changed
    }

    pub(crate) fn needs_updates(&self) -> bool {
        self.state.playing || (self.state.duration_secs.is_none() && unsafe {
            self.player.currentItem().is_some_and(|item| item.status() != AVPlayerItemStatus::Failed)
        })
    }

    fn seek(&mut self, seconds: f64) {
        let Some(duration) = self.state.duration_secs else { return };
        let Some(time) = CMTime::seek_time(seconds, duration) else { return };
        let _: () = unsafe { objc2::msg_send![&*self.player, seekToTime: time] };
        self.state.current_secs = seconds.clamp(0.0, duration);
    }

    pub(crate) fn act(&mut self, action: MediaAction) {
        match action {
            MediaAction::Seek(seconds) => self.seek(seconds),
            MediaAction::ToggleMute => unsafe {
                self.player.setMuted(!self.player.isMuted());
                self.state.muted = self.player.isMuted();
            },
            MediaAction::PlayPause => unsafe {
                self.sync(); // The item may have finished since the last timer tick.
                if self.state.playing {
                    self.player.pause();
                } else {
                    if self.player.currentItem().is_none() {
                        let Some(url) = NSURL::from_file_path(&self.path) else { return };
                        let item = AVPlayerItem::playerItemWithURL(&url, self.player.mtm());
                        self.player.replaceCurrentItemWithPlayerItem(Some(&item));
                    } else if self.state.near_end() {
                        self.seek(0.0);
                    }
                    self.player.play();
                }
                self.sync();
            },
        }
    }

    pub(crate) fn show_video(&mut self, parent: &objc2_app_kit::NSView, bounds: gpui::Bounds<gpui::Pixels>) {
        use objc2_foundation::{NSPoint, NSRect, NSSize};
        if bounds.is_empty() {
            if let Some(view) = self.view.take() {
                view.removeFromSuperview();
            }
            return;
        }
        let x = f64::from(bounds.origin.x);
        let y = f64::from(bounds.origin.y);
        let w = f64::from(bounds.size.width);
        let h = f64::from(bounds.size.height);
        let y = if parent.isFlipped() { y } else { parent.bounds().size.height - y - h };
        let frame = NSRect::new(NSPoint::new(x, y), NSSize::new(w, h));

        if let Some(view) = &self.view {
            if media_frame_changed(view.frame(), frame) {
                view.setFrame(frame);
            }
            return;
        }
        unsafe {
            let view = AVPlayerView::initWithFrame(AVPlayerView::alloc(parent.mtm()), frame);
            view.setControlsStyle(AVPlayerViewControlsStyle::None);
            view.setPlayer(Some(&self.player));
            parent.addSubview(&view);
            self.view = Some(view);
        }
    }
}

impl Drop for MediaPlayback {
    fn drop(&mut self) {
        unsafe { self.player.pause() };
        if let Some(view) = &self.view {
            view.removeFromSuperview();
        }
    }
}

pub(crate) fn media_frame_changed(old: objc2_foundation::NSRect, new: objc2_foundation::NSRect) -> bool {
    const EPSILON: f64 = 0.01; // AppKit points
    (old.origin.x - new.origin.x).abs() > EPSILON
        || (old.origin.y - new.origin.y).abs() > EPSILON
        || (old.size.width - new.size.width).abs() > EPSILON
        || (old.size.height - new.size.height).abs() > EPSILON
}

/// A centered frame for image-like previews. Documents (PDF pages) get a
/// white page so black-on-transparent content stays readable on dark themes.
pub(crate) fn preview_frame(content: AnyElement, white_page: bool) -> gpui::Div {
    div()
        .relative()
        .flex_1()
        .min_h_0()
        .flex()
        .items_center()
        .justify_center()
        .p_2()
        .rounded_md()
        .when(white_page, |d| d.bg(rgb(0xffffff)))
        .child(content)
}

/// The big icon + a short note, for items without a richer preview.
pub(crate) fn preview_placeholder(path: &Path, note: &str) -> AnyElement {
    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_2()
        .child(icon_element_sized(path, path.is_dir(), 96.0))
        .child(div().text_xs().text_color(rgb(theme().text_dim)).child(note.to_string()))
        .into_any_element()
}

/// A dim one-line footnote under a preview ("Showing the first 1 MB").
pub(crate) fn preview_note(text: &str) -> AnyElement {
    div()
        .flex_none()
        .px_2()
        .py_1()
        .border_t_1()
        .border_color(rgb(theme().border))
        .text_xs()
        .text_color(rgb(theme().text_dim))
        .child(text.to_string())
        .into_any_element()
}

/// Inline Markdown text with its bold / italic / code / link runs.
fn md_styled(text: &MdText) -> StyledText {
    let t = theme();
    StyledText::new(text.text.clone()).with_highlights(text.spans.iter().map(|(r, s)| {
        let mut h = HighlightStyle::default();
        if s.bold {
            h.font_weight = Some(FontWeight::BOLD);
        }
        if s.italic {
            h.font_style = Some(gpui::FontStyle::Italic);
        }
        if s.code {
            h.background_color = Some(Theme::alpha(t.text, 0x18).into());
        }
        if s.link {
            h.color = Some(rgb(t.accent).into());
            h.underline = Some(gpui::UnderlineStyle { thickness: px(1.0), ..Default::default() });
        }
        (r.clone(), h)
    }))
}

pub(crate) fn render_md_block(b: &MdBlock) -> AnyElement {
    let t = theme();
    match b {
        MdBlock::Heading(level, text) => div()
            .font_weight(FontWeight::BOLD)
            .when(*level == 1, |d| d.text_xl().pb_1().border_b_1().border_color(rgb(t.border)))
            .when(*level == 2, |d| d.text_lg())
            .when(*level >= 3, |d| d.text_base())
            .child(md_styled(text))
            .into_any_element(),
        MdBlock::Para(text) => div().child(md_styled(text)).into_any_element(),
        MdBlock::Item(depth, num, text) => div()
            .flex()
            .gap_2()
            .pl(px(*depth as f32 * 16.0))
            .child(
                div()
                    .flex_none()
                    .text_color(rgb(t.text_dim))
                    .child(num.map(|n| format!("{n}.")).unwrap_or_else(|| "•".to_string())),
            )
            .child(div().flex_1().min_w_0().child(md_styled(text)))
            .into_any_element(),
        MdBlock::Quote(text) => div()
            .pl_3()
            .border_l_2()
            .border_color(rgb(t.border_strong))
            .text_color(rgb(t.text_muted))
            .child(md_styled(text))
            .into_any_element(),
        MdBlock::Code(code) => {
            let lines: Vec<_> = code.lines().take(400).map(|line| line.replace('\t', "    ")).collect();
            let columns = lines.iter().map(|line| line.chars().count()).max().unwrap_or(0);
            div().flex_none().min_w(px(16.0 + columns as f32 * 7.4)).p_2().rounded_md()
                .bg(Theme::alpha(t.text, 0x10)).text_xs().font_family("Menlo")
                .children(lines.into_iter().map(|line| div().whitespace_nowrap().child(line)))
                .into_any_element()
        }
        MdBlock::Rule => div().h(px(1.0)).bg(rgb(t.border)).into_any_element(),
    }
}

/// Everything we display in the Information inspector for one file.
#[derive(Clone)]
pub(crate) struct FileInfo {
    is_dir: bool,
    pub(crate) size: String,
    created: Option<std::time::SystemTime>,
    modified: Option<std::time::SystemTime>,
    accessed: Option<std::time::SystemTime>,
    pub(crate) dimensions: Option<String>,
    color: Option<image::ColorType>,
    signed: Option<CodeSignature>,
}

impl FileInfo {
    pub(crate) fn kind(&self, path: &Path) -> String {
        kind_display_label(&path.file_name().unwrap_or_default().to_string_lossy(), self.is_dir)
    }

    pub(crate) fn created(&self) -> String {
        format_date(self.created)
    }

    pub(crate) fn modified(&self) -> String {
        format_date(self.modified)
    }

    pub(crate) fn accessed(&self) -> String {
        format_date(self.accessed)
    }

    pub(crate) fn color(&self) -> Option<&'static str> {
        self.color.map(color_label)
    }

    pub(crate) fn signature(&self) -> Option<&str> {
        match self.signed.as_ref()? {
            CodeSignature::Unsigned => Some(i18n::s().not_signed),
            CodeSignature::Signed => Some(i18n::s().signed),
            CodeSignature::Authority(name) => Some(name),
        }
    }
}

#[derive(Clone)]
enum CodeSignature {
    Unsigned,
    Signed,
    Authority(String),
}

/// Gather file information (cheap calls only; image header read, optional
/// codesign check). Safe to call off the render thread.
pub(crate) fn gather_info(path: &Path) -> FileInfo {
    let md = fs::metadata(path).ok();
    let is_dir = md.as_ref().map(|m| m.is_dir()).unwrap_or(false);
    let size = md.as_ref().map(|m| format_size(is_dir, m.len())).unwrap_or_else(|| "--".into());
    let created = md.as_ref().and_then(|m| m.created().ok());
    let modified = md.as_ref().and_then(|m| m.modified().ok());
    let accessed = md.as_ref().and_then(|m| m.accessed().ok());

    // Image dimensions + color, both from the header only (no full decode).
    let (mut dimensions, mut color) = (None, None);
    if let Ok((w, h)) = image::image_dimensions(path) {
        dimensions = Some(format!("{w} × {h}"));
        use image::ImageDecoder;
        if let Ok(reader) = image::ImageReader::open(path).and_then(|r| r.with_guessed_format()) {
            if let Ok(decoder) = reader.into_decoder() {
                color = Some(decoder.color_type());
            }
        }
    }

    // Code signature (apps / binaries). Cheap-ish; only run for plausible items.
    let signed = code_signature(path, is_dir);

    FileInfo {
        is_dir,
        size,
        created,
        modified,
        accessed,
        dimensions,
        color,
        signed,
    }
}

fn color_label(c: image::ColorType) -> &'static str {
    use image::ColorType::*;
    let strings = i18n::s();
    match c {
        L8 | L16 => strings.grayscale,
        La8 | La16 => strings.grayscale_alpha,
        Rgb8 | Rgb16 | Rgb32F => strings.rgb,
        Rgba8 | Rgba16 | Rgba32F => strings.rgb_alpha,
        _ => strings.other,
    }
}

/// Returns a short code-signature status for apps/executables, else `None`.
fn code_signature(path: &Path, is_dir: bool) -> Option<CodeSignature> {
    let is_app = path.extension().and_then(|e| e.to_str()) == Some("app");
    if !is_app && is_dir {
        return None;
    }
    let out = Command::new("codesign")
        .args(["-dv", "--verbose=2"])
        .arg(path)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        return is_app.then_some(CodeSignature::Unsigned);
    }
    let authority = text
        .lines()
        .find_map(|l| l.strip_prefix("Authority="))
        .map(|a| a.to_string());
    Some(authority.map_or(CodeSignature::Signed, CodeSignature::Authority))
}
