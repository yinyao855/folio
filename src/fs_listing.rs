use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use gpui::{Context, prelude::*};
use rayon::prelude::*;

use crate::app::Folio;
use crate::macos::{cloud_kind, DATALESS_STAT};
use crate::model::{Entry, kind_label, SortKey};
use crate::prefs::prefs;
use crate::preview::{FileInfo, INFO_CACHE};

/// List a folder's visible subdirectories (sorted case-insensitively) plus its
/// current mtime. Used by the waterfall sidebar tree; runs off the main thread
/// (may block on I/O). The mtime lets the watcher detect outside changes.
pub(crate) fn read_subdirs(dir: &Path) -> (Vec<PathBuf>, Option<SystemTime>) {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            let is_dir = match e.file_type() {
                Ok(ft) if ft.is_dir() => true,
                Ok(ft) if ft.is_symlink() => p.is_dir(),
                _ => false,
            };
            let hidden = p
                .file_name()
                .map(|n| n.to_string_lossy().starts_with('.'))
                .unwrap_or(false);
            if is_dir && !hidden {
                out.push(p);
            }
        }
    }
    out.sort_by_cached_key(|p| {
        p.file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    });
    let mtime = fs::metadata(dir).ok().and_then(|m| m.modified().ok());
    (out, mtime)
}

/// A size-capped map with least-recently-used eviction. Once over `cap` it
/// drops the oldest quarter in one go, so eviction stays amortized O(1).
pub(crate) struct Lru<K, V> {
    map: HashMap<K, (V, u64)>,
    tick: u64,
    cap: usize,
}

impl<K: std::hash::Hash + Eq, V> Lru<K, V> {
    pub(crate) fn new(cap: usize) -> Self {
        Lru { map: HashMap::new(), tick: 0, cap: cap.max(4) }
    }

    pub(crate) fn get<Q>(&mut self, k: &Q) -> Option<&V>
    where
        K: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        self.tick += 1;
        let tick = self.tick;
        self.map.get_mut(k).map(|(v, t)| {
            *t = tick;
            &*v
        })
    }

    pub(crate) fn insert(&mut self, k: K, v: V) {
        self.tick += 1;
        self.map.insert(k, (v, self.tick));
        if self.map.len() > self.cap {
            let mut ticks: Vec<u64> = self.map.values().map(|(_, t)| *t).collect();
            let cut = self.map.len() / 4;
            let (_, &mut nth, _) = ticks.select_nth_unstable(cut);
            self.map.retain(|_, (_, t)| *t > nth);
        }
    }

    fn remove<Q>(&mut self, k: &Q) -> Option<V>
    where
        K: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        self.map.remove(k).map(|(v, _)| v)
    }

    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }
}

/// A file's identity for cache validation: size + mtime from one `stat`
/// (following symlinks, like the listing). Anything cached against a stale
/// fingerprint is dropped.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Fingerprint {
    size: u64,
    mtime: Option<SystemTime>,
}

pub(crate) fn fingerprint(path: &Path) -> Option<Fingerprint> {
    let m = fs::metadata(path).ok()?;
    Some(Fingerprint { size: m.len(), mtime: m.modified().ok() })
}

impl Entry {
    fn fingerprint(&self) -> Fingerprint {
        Fingerprint { size: self.size, mtime: self.modified }
    }
}

/// Recursively-summed folder sizes for List view, computed off-thread and
/// cached (a folder can hold millions of files; we never walk on the render
/// thread). `u64::MAX` is a sentinel: the folder blew past the entry cap, so we
/// show "--" rather than a wrong number. Each total is stored with the folder's
/// mtime at the time of the walk: a re-listing that shows a newer mtime (a
/// child added/removed) or a watcher event inside it drops the total.
static FOLDER_SIZE: OnceLock<Mutex<Lru<PathBuf, (Option<SystemTime>, u64)>>> = OnceLock::new();
pub(crate) static FOLDER_SIZE_PENDING: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
/// Stop summing a folder past this many entries (bounds cost on huge trees like
/// `/` or a home with node_modules); such folders show "--".
const FOLDER_SIZE_CAP: usize = 400_000;
/// How many folder totals are kept.
const FOLDER_SIZE_CACHE_CAP: usize = 4096;

fn folder_sizes() -> std::sync::MutexGuard<'static, Lru<PathBuf, (Option<SystemTime>, u64)>> {
    FOLDER_SIZE.get_or_init(|| Mutex::new(Lru::new(FOLDER_SIZE_CACHE_CAP))).lock().unwrap()
}

pub(crate) fn folder_size_lookup(path: &Path) -> Option<u64> {
    folder_sizes().get(path).map(|(_, size)| *size)
}

pub(crate) fn folder_size_store(dir: PathBuf, mtime: Option<SystemTime>, size: u64) {
    folder_sizes().insert(dir, (mtime, size));
}

/// Something changed at `path`: every cached folder total that includes it
/// (each ancestor) is now wrong.
fn forget_folder_sizes_above(path: &Path) {
    let mut sizes = folder_sizes();
    for a in path.ancestors() {
        sizes.remove(a);
    }
}

thread_local! {
    /// Fingerprint + last-use tick for each `INFO_CACHE` entry, so a reload
    /// can drop info for files that changed and the cache stays bounded.
    static INFO_META: RefCell<Lru<PathBuf, Option<Fingerprint>>> = RefCell::new(Lru::new(INFO_CACHE_CAP));
}

/// How many files' gathered info is kept.
const INFO_CACHE_CAP: usize = 1024;

/// Cache gathered info for `path`, stamped with its fingerprint. Info evicted
/// from the bounded metadata map is dropped from `INFO_CACHE` too.
pub(crate) fn info_cache_insert(path: PathBuf, info: FileInfo, fp: Option<Fingerprint>) {
    INFO_META.with(|m| {
        let mut m = m.borrow_mut();
        m.insert(path.clone(), fp);
        INFO_CACHE.with(|c| {
            let mut c = c.borrow_mut();
            c.insert(path, info);
            if c.len() > m.len() {
                c.retain(|k, _| m.map.contains_key(k));
            }
        });
    });
}

fn info_cache_forget(path: &Path) {
    INFO_META.with(|m| m.borrow_mut().remove(path));
    INFO_CACHE.with(|c| c.borrow_mut().remove(path));
}

/// A fresh stat'd listing of `dir` arrived: drop cached folder totals and file
/// info whose fingerprint no longer matches what's on disk. Walks the (small,
/// bounded) caches rather than the listing, so a 100k-entry folder costs no
/// more than an empty one when nothing in it is cached.
pub(crate) fn validate_listing_caches(dir: &Path, entries: &[Entry]) {
    // A container's Documents directory can be listed under the Drive root
    // (or a symlink to it), outside its physical parent.
    let mobile_docs = std::cell::LazyCell::new(|| {
        if dir == crate::macos::icloud_drive_root() {
            dir.parent()
        } else {
            entries.iter().find_map(|e| e.target.as_deref())?.parent()?.parent()
        }
    });
    let by_path = std::cell::LazyCell::new(|| {
        entries.iter().map(|entry| (entry.path(dir), entry)).collect::<HashMap<_, _>>()
    });
    let recents = crate::macos::is_finder_recents(dir);
    let in_listing = |p: &Path| {
        if recents {
            return by_path.contains_key(p);
        }
        p.parent() == Some(dir) || crate::macos::icloud_container_for_docs(p)
            .is_some_and(|container| container.parent() == *mobile_docs)
    };
    let cached_sizes: Vec<_> = folder_sizes().map.iter()
        .filter(|(p, _)| in_listing(p))
        .map(|(p, ((mtime, _), _))| (p.clone(), *mtime))
        .collect();
    let cached_info: Vec<_> = INFO_META.with(|m| m.borrow().map.iter()
        .filter(|(p, _)| in_listing(p))
        .map(|(p, (fp, _))| (p.clone(), *fp))
        .collect());
    if cached_sizes.is_empty() && cached_info.is_empty() {
        return;
    }
    let mut sizes = folder_sizes();
    for (p, mtime) in cached_sizes {
        if by_path.get(&p).map(|e| e.modified) != Some(mtime) {
            sizes.remove(&p);
        }
    }
    drop(sizes);
    for (p, fp) in cached_info {
        if by_path.get(&p).map(|e| e.fingerprint()) != fp {
            info_cache_forget(&p);
        }
    }
}

/// The watcher saw a change at `path`: drop everything cached about it (and
/// about the folders whose totals/counts include it).
pub(crate) fn invalidate_path_caches(path: &Path) {
    forget_folder_sizes_above(path);
    info_cache_forget(path);
    if let Some(parent) = path.parent() {
        info_cache_forget(parent);
    }
    if let Some(m) = DATALESS_STAT.get() {
        m.lock().unwrap().remove(path);
    }
}

/// Total bytes of all files under `dir` (jwalk, parallel, symlinks not
/// followed). Returns `u64::MAX` if the tree exceeds [`FOLDER_SIZE_CAP`].
pub(crate) fn dir_total_size(dir: &Path) -> u64 {
    let mut total: u64 = 0;
    let mut count: usize = 0;
    for entry in jwalk::WalkDir::new(dir).skip_hidden(false) {
        count += 1;
        if count > FOLDER_SIZE_CAP {
            return u64::MAX;
        }
        if let Ok(e) = entry {
            if let Ok(m) = e.metadata() {
                if m.is_file() {
                    total += m.len();
                }
            }
        }
    }
    total
}

/// `stat` results for sidebar rows (bookmarks, group members, favorites),
/// cached so `render` never touches the filesystem per frame — a single dead
/// network bookmark would otherwise freeze every repaint. Stale entries are
/// re-checked on a background thread.
static DIR_STAT: OnceLock<Mutex<HashMap<PathBuf, (bool, Instant)>>> = OnceLock::new();
static DIR_STAT_SCANNING: AtomicBool = AtomicBool::new(false);

pub(crate) fn cached_is_dir(path: &Path) -> bool {
    const TTL: Duration = Duration::from_secs(3);
    let map = DIR_STAT.get_or_init(|| Mutex::new(HashMap::new()));
    let hit = map.lock().unwrap().get(path).copied();
    match hit {
        Some((v, at)) => {
            if at.elapsed() > TTL && !DIR_STAT_SCANNING.swap(true, Ordering::SeqCst) {
                std::thread::spawn(|| {
                    let map = DIR_STAT.get().unwrap();
                    let stale: Vec<PathBuf> = {
                        let m = map.lock().unwrap();
                        m.iter()
                            .filter(|(_, (_, at))| at.elapsed() > TTL)
                            .map(|(p, _)| p.clone())
                            .collect()
                    };
                    for p in stale {
                        let v = p.is_dir(); // may block; we're off-thread
                        map.lock().unwrap().insert(p, (v, Instant::now()));
                    }
                    DIR_STAT_SCANNING.store(false, Ordering::SeqCst);
                });
            }
            v
        }
        None => {
            // First sighting (startup / newly added): one synchronous stat so
            // the answer is correct immediately.
            let v = path.is_dir();
            map.lock().unwrap().insert(path.to_path_buf(), (v, Instant::now()));
            v
        }
    }
}

/// A cheap listing plus the folder signature taken just before it was read.
pub(crate) type Listing = (Option<DirSig>, std::io::Result<Vec<Entry>>);

/// How long navigating to a folder waits on the UI thread for its cheap
/// listing before painting an empty list and letting it arrive async. Local
/// folders list well inside this (no empty flash); a slow or dead network
/// mount can never stall a frame for longer.
pub(crate) const FAST_LOAD_BUDGET: Duration = Duration::from_millis(12);

/// Most entries a single listing will hold. A folder past this (millions of
/// files dumped by some tool) is cut off rather than allowed to eat memory and
/// stall the stat pass for minutes.
const LISTING_CAP: usize = 500_000;

/// Mirror of `Prefs::show_hidden` that the background listing threads read.
pub(crate) static SHOW_HIDDEN: AtomicBool = AtomicBool::new(false);

/// Whether a listing should include `name` (dotfiles only when shown).
fn listed_name(name: &std::ffi::OsStr) -> bool {
    SHOW_HIDDEN.load(Ordering::Relaxed) || name.as_encoded_bytes().first() != Some(&b'.')
}

#[cfg(test)]
pub(crate) fn read_entries(dir: &Path) -> Vec<Entry> {
    read_entries_result(dir).unwrap_or_default()
}

/// Only consult File Provider when the underlying directory really had no
/// children (a directory containing only hidden names is already enumerated).
fn directory_items<T>(dir: &Path, local: impl Fn(fs::DirEntry) -> T,
                      coordinated: impl Fn(OsString) -> T) -> std::io::Result<Vec<T>> {
    let read = (|| {
        let mut children = fs::read_dir(dir)?;
        let Some(first) = children.next() else { return Ok(None) };
        let mut items = Vec::new();
        for child in std::iter::once(first).chain(children) {
            let child = child?;
            if listed_name(&child.file_name()) {
                items.push(local(child));
                if items.len() == LISTING_CAP { break; }
            }
        }
        Ok(Some(items))
    })();
    let error = match read {
        Ok(Some(items)) => return Ok(items),
        Ok(None) => None,
        Err(error) => Some(error),
    };
    if crate::macos::cloud_kind(dir).is_none() {
        return error.map_or_else(|| Ok(Vec::new()), Err);
    }
    match crate::macos::enumerate_cloud_dir_coordinated(dir) {
        Ok(names) if names.is_empty() => error.map_or_else(|| Ok(Vec::new()), Err),
        Ok(names) => Ok(names.into_iter().filter(|n| listed_name(n)).take(LISTING_CAP).map(coordinated).collect()),
        Err(provider) => Err(match error {
            Some(local) if provider.kind() != std::io::ErrorKind::PermissionDenied => local,
            _ => provider,
        }),
    }
}

pub(crate) fn append_icloud_app_containers(dir: &Path, entries: &mut Vec<Entry>, with_metadata: bool) {
    if crate::macos::is_icloud_drive_root(dir) {
        let root = crate::macos::icloud_drive_root();
        let parent = root.parent().expect("iCloud Drive has a Mobile Documents parent");
        merge_icloud_app_containers(dir, entries, crate::macos::icloud_app_containers_in(parent, with_metadata));
    }
}

pub(crate) fn merge_icloud_app_containers(dir: &Path, entries: &mut Vec<Entry>, mut containers: Vec<Entry>) {
    if containers.is_empty() {
        return;
    }
    // A stable winner when two apps publish the same display name.
    containers.sort_by(|a, b| a.target.cmp(&b.target));
    let mut paths: HashSet<_> = entries.iter().map(|e| e.path(dir)).collect();
    let mut names: HashSet<_> = entries.iter().map(|e| e.name.to_lowercase()).collect();
    for entry in containers {
        let name = entry.name.to_lowercase();
        if !names.contains(&name) && paths.insert(entry.path(dir)) {
            names.insert(name);
            entries.push(entry);
        }
    }
}

pub(crate) fn is_macos_package(path: &Path) -> bool {
    const EXTENSIONS: &[&str] = &[
        "app", "pages", "numbers", "key", "rtfd", "bundle", "framework", "xcodeproj", "xcworkspace", "playground",
    ];
    path.extension().is_some_and(|ext| EXTENSIONS.iter().any(|known| ext.eq_ignore_ascii_case(known)))
}

pub(crate) fn recents_entries(items: &[(PathBuf, Option<SystemTime>)], with_metadata: bool) -> Vec<Entry> {
    items.iter().filter_map(|(path, last_used)| {
        let md = fs::metadata(path).ok()?;
        let is_dir = md.is_dir() && !is_macos_package(path);
        Some(Entry {
            name: path.file_name()?.to_string_lossy().into_owned(),
            is_dir,
            size: if with_metadata && !is_dir { md.len() } else { 0 },
            modified: if with_metadata { md.modified().ok().or(*last_used) } else { *last_used },
            created: if with_metadata { md.created().ok() } else { None },
            loaded: with_metadata,
            target: Some(path.clone()),
        })
    }).collect()
}

/// Read a directory's entries with full metadata, sorted by the default sort.
/// The names come from one readdir; the stats run in parallel to overlap I/O.
pub(crate) fn read_entries_result(dir: &Path) -> std::io::Result<Vec<Entry>> {
    if crate::macos::is_finder_recents(dir) {
        return Ok(recents_entries(&crate::macos::query_finder_recents(dir)?, true));
    }
    let names = directory_items(dir, |child| child.file_name(), |name| name)?;
    let mut entries: Vec<Entry> = names
        .par_iter()
        .with_min_len(64)
        .map(|n| {
            // One stat, following symlinks: gives is_dir, size, and mtime.
            let md = fs::metadata(dir.join(n)).ok();
            Entry {
                name: n.to_string_lossy().into_owned(),
                is_dir: md.as_ref().map(|m| m.is_dir()).unwrap_or(false),
                size: md.as_ref().map(|m| m.len()).unwrap_or(0),
                modified: md.as_ref().and_then(|m| m.modified().ok()),
                created: md.as_ref().and_then(|m| m.created().ok()),
                loaded: true,
                target: None,
            }
        })
        .collect();
    append_icloud_app_containers(dir, &mut entries, true);
    sort_default(&mut entries);
    Ok(entries)
}

/// Read a directory's entries cheaply — names + folder/file from the readdir
/// `d_type`, with **no** per-file `stat` (only symlinks are resolved). This is
/// near-instant even for very large folders; size/dates fill in later.
pub(crate) fn read_entries_fast(dir: &Path) -> Vec<Entry> {
    read_entries_fast_result(dir).unwrap_or_default()
}

pub(crate) fn read_entries_fast_result(dir: &Path) -> std::io::Result<Vec<Entry>> {
    if crate::macos::is_finder_recents(dir) {
        return Ok(recents_entries(&crate::macos::query_finder_recents(dir)?, false));
    }
    let mut entries = directory_items(dir, |child| {
        let is_dir = child.file_type().is_ok_and(|t| t.is_dir() || (t.is_symlink() && child.path().is_dir()));
        Entry::unloaded(child.file_name().to_string_lossy().into_owned(), is_dir)
    }, |name| {
        let is_dir = dir.join(&name).is_dir();
        Entry::unloaded(name.to_string_lossy().into_owned(), is_dir)
    })?;
    append_icloud_app_containers(dir, &mut entries, false);
    sort_default(&mut entries);
    Ok(entries)
}

/// Finder-style "natural" comparison of two already case-folded names: runs of
/// digits compare by numeric value ("file2" < "file10"); leading zeros only
/// break a tie when the names are otherwise equal ("a01" < "a1", yet
/// "a1b" < "a01c"); everything else compares bytewise (i.e. by code point,
/// since the input is UTF-8 — accents aren't folded, so "é" sorts after "z").
pub(crate) fn natural_compare(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut i, mut j) = (0, 0);
    let mut zeros_tie = Ordering::Equal;
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let (na, ea) = take_number(a, i);
            let (nb, eb) = take_number(b, j);
            // Fewer significant digits = smaller number; equal lengths compare
            // digit by digit.
            let ord = na.len().cmp(&nb.len()).then_with(|| na.cmp(nb));
            if ord != Ordering::Equal {
                return ord;
            }
            if zeros_tie == Ordering::Equal {
                zeros_tie = a[i..ea].cmp(&b[j..eb]);
            }
            i = ea;
            j = eb;
        } else {
            if a[i] != b[j] {
                return a[i].cmp(&b[j]);
            }
            i += 1;
            j += 1;
        }
    }
    (a.len() - i).cmp(&(b.len() - j)).then(zeros_tie)
}

/// The digit run starting at `start`: (its significant digits — leading zeros
/// stripped — and the index just past the run).
fn take_number(bytes: &[u8], start: usize) -> (&[u8], usize) {
    let mut end = start;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    let mut sig = start;
    while sig < end && bytes[sig] == b'0' {
        sig += 1;
    }
    (&bytes[sig..end], end)
}

/// Precomputed name sort key: case-folded once (so a sort doesn't re-lowercase
/// on every comparison), ordered naturally, then by the raw name so names that
/// fold the same ("Readme" / "README") still get one deterministic order.
#[derive(PartialEq, Eq)]
pub(crate) struct NatKey {
    folded: String,
    raw: String,
}

impl NatKey {
    pub(crate) fn new(name: &str) -> Self {
        let folded = if name.is_ascii() { name.to_ascii_lowercase() } else { name.to_lowercase() };
        NatKey { folded, raw: name.to_string() }
    }
}

impl Ord for NatKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        natural_compare(self.folded.as_bytes(), other.folded.as_bytes()).then_with(|| self.raw.cmp(&other.raw))
    }
}

impl PartialOrd for NatKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// The default ordering (folders first, then natural name). Uses
/// `sort_by_cached_key` so each key is built once, not on every compare.
pub(crate) fn sort_default(entries: &mut [Entry]) {
    sort_entries(entries, SortKey::None, true, true);
}

thread_local! {
    /// Cache of directory listings for Column view, so it isn't re-read from
    /// disk on every frame: dir → (listing, stale). A stale listing is still
    /// shown while a background read refreshes it (no empty-column flash).
    static COL_ENTRIES: RefCell<HashMap<PathBuf, (Vec<Entry>, bool)>> = RefCell::new(HashMap::new());
    /// Folders with a background column read in flight (one read per folder).
    static COL_PENDING: RefCell<HashSet<PathBuf>> = RefCell::new(HashSet::new());
    /// In-flight folders that changed again mid-read: their result is stored
    /// still-stale so the next frame reads once more.
    static COL_REDIRTY: RefCell<HashSet<PathBuf>> = RefCell::new(HashSet::new());
}

/// How many folder listings Column view keeps cached.
const COL_CACHE_CAP: usize = 64;

/// Directory listing for a column (cached; default sort). Never touches the
/// disk on the calling (UI) thread: a miss, or a listing marked stale by a
/// refresh or the watcher, kicks off one background read for that folder and
/// repaints when it lands. Meanwhile the old listing (or an empty column) shows.
pub(crate) fn column_entries(dir: &Path, cx: &Context<Folio>) -> Vec<Entry> {
    let (hit, stale) = COL_ENTRIES.with(|c| match c.borrow().get(dir) {
        Some((v, stale)) => (Some(v.clone()), *stale),
        None => (None, true),
    });
    if stale && COL_PENDING.with(|p| p.borrow_mut().insert(dir.to_path_buf())) {
        let dir = dir.to_path_buf();
        cx.spawn(async move |this, cx| {
            let d = dir.clone();
            // Columns only show name + icon, so the cheap (no-stat) read is enough.
            let mut v = cx.background_spawn(async move { read_entries_fast(&d) }).await;
            if !prefs().folders_first {
                sort_entries(&mut v, SortKey::None, true, false);
            }
            COL_PENDING.with(|p| p.borrow_mut().remove(&dir));
            let stale = COL_REDIRTY.with(|r| r.borrow_mut().remove(&dir));
            let _ = this.update(cx, |_, cx| {
                Folio::prewarm_container_icons(&v, cx);
                store_column_listing(dir, v, stale);
                cx.notify();
            });
        })
        .detach();
    }
    hit.unwrap_or_default()
}

pub(crate) fn resort_column_cache(folders_first: bool) {
    COL_ENTRIES.with(|cache| {
        for (entries, _) in cache.borrow_mut().values_mut() {
            sort_entries(entries, SortKey::None, true, folders_first);
        }
    });
}

fn store_column_listing(dir: PathBuf, v: Vec<Entry>, stale: bool) {
    COL_ENTRIES.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() >= COL_CACHE_CAP && !c.contains_key(&dir) {
            // Shed stale listings first; if that's not enough, start over.
            c.retain(|_, (_, s)| !*s);
            if c.len() >= COL_CACHE_CAP {
                c.clear();
            }
        }
        c.insert(dir, (v, stale));
    });
}

/// Mark every cached column listing stale: each is re-read in the background
/// the next time it's shown, and keeps showing until then.
pub(crate) fn clear_column_cache() {
    COL_ENTRIES.with(|c| {
        for (_, s) in c.borrow_mut().values_mut() {
            *s = true;
        }
    });
    COL_PENDING.with(|p| COL_REDIRTY.with(|r| r.borrow_mut().extend(p.borrow().iter().cloned())));
}

/// Mark one folder's cached column listing stale so the next frame re-reads it.
pub(crate) fn forget_column_listing(dir: &Path) {
    COL_ENTRIES.with(|c| {
        if let Some((_, s)) = c.borrow_mut().get_mut(dir) {
            *s = true;
        }
    });
    if COL_PENDING.with(|p| p.borrow().contains(dir)) {
        COL_REDIRTY.with(|r| r.borrow_mut().insert(dir.to_path_buf()));
    }
}

/// What the folder watcher compares to spot outside changes. The folder's
/// mtime covers local disks (any create/delete/rename bumps it); cloud stores
/// (Dropbox, OneDrive, iCloud…) add files without touching it, so for those a
/// hash of the entry names is folded in too. `None` if the folder can't be
/// stat'd (gone, or no permission).
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct DirSig {
    mtime: Option<SystemTime>,
    names: u64,
}

pub(crate) fn dir_sig(dir: &Path) -> Option<DirSig> {
    use std::hash::{Hash, Hasher};
    let mtime = fs::metadata(dir).ok()?.modified().ok();
    let mut names = 0u64;
    if cloud_kind(dir).is_some() {
        if let Ok(rd) = fs::read_dir(dir) {
            // Order-independent: sum of per-name hashes, plus the count.
            for e in rd.flatten() {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                e.file_name().hash(&mut h);
                names = names.wrapping_add(h.finish()).wrapping_add(1);
            }
        }
    }
    Some(DirSig { mtime, names })
}

/// How long the folder watcher gathers FSEvents before handing them over as
/// one batch: a big copy or an unzip produces thousands of events, but the UI
/// should re-list each affected folder once.
const WATCH_COALESCE: Duration = Duration::from_millis(100);

/// One coalesced batch of filesystem changes for the UI.
#[derive(Default, Debug)]
pub(crate) struct FsBatch {
    /// Watched folders (as the panes name them) whose contents changed.
    pub(crate) dirs: HashSet<PathBuf>,
    /// The changed paths themselves, for cache invalidation.
    pub(crate) paths: Vec<PathBuf>,
}

enum WatchMsg {
    Stop,
    /// Replace the watched set with these folders.
    Set(Vec<PathBuf>),
    Event(notify::Result<notify::Event>),
}

/// Live folder watching through FSEvents (the `notify` crate), so a new
/// download, an in-place write that grows a file, or a delete from another app
/// shows up within ~100 ms. Each shown folder is watched non-recursively; a
/// dedicated thread owns the watcher (re-targeting restarts the FSEvents
/// stream — kept off the UI thread), coalesces events, and sends batches over
/// a channel that an async task on the main thread drains.
///
/// Network mounts aren't watched (FSEvents only sees changes made from this
/// Mac); they, cloud folders, and anything that failed to watch stay on the
/// 1 s signature poller. `covered` is the set the poller can skip.
pub(crate) struct FolderWatcher {
    tx: std::sync::mpsc::Sender<WatchMsg>,
    pub(crate) covered: Arc<Mutex<HashSet<PathBuf>>>,
}

impl Drop for FolderWatcher {
    fn drop(&mut self) {
        // The native watcher callback also owns a sender, so disconnecting
        // our sender alone cannot wake the idle watcher thread.
        let _ = self.tx.send(WatchMsg::Stop);
    }
}

impl FolderWatcher {
    pub(crate) fn spawn(out: futures::channel::mpsc::UnboundedSender<FsBatch>) -> Option<Self> {
        let (tx, rx) = std::sync::mpsc::channel();
        let events = tx.clone();
        let watcher = notify::recommended_watcher(move |res| {
            let _ = events.send(WatchMsg::Event(res));
        })
        .ok()?;
        let covered: Arc<Mutex<HashSet<PathBuf>>> = Arc::default();
        let cov = covered.clone();
        std::thread::Builder::new()
            .name("folder-watch".into())
            .spawn(move || watch_loop(watcher, rx, out, cov))
            .ok()?;
        Some(FolderWatcher { tx, covered })
    }

    pub(crate) fn set(&self, dirs: Vec<PathBuf>) {
        let _ = self.tx.send(WatchMsg::Set(dirs));
    }
}

/// The watcher thread: apply re-targets, fold events into batches, and flush
/// each batch [`WATCH_COALESCE`] after its first event.
fn watch_loop(
    mut watcher: notify::RecommendedWatcher,
    rx: std::sync::mpsc::Receiver<WatchMsg>,
    out: futures::channel::mpsc::UnboundedSender<FsBatch>,
    covered: Arc<Mutex<HashSet<PathBuf>>>,
) {
    use std::sync::mpsc::RecvTimeoutError;
    // Shown folder → the canonical path it's watched under. FSEvents reports
    // real paths (`/tmp/x` arrives as `/private/tmp/x`), so events are matched
    // against the canonical side.
    let mut watched: HashMap<PathBuf, PathBuf> = HashMap::new();
    let mut batch: Option<(Instant, FsBatch)> = None;
    loop {
        // Flush first, so a constant event stream can't starve the deadline.
        if batch.as_ref().is_some_and(|(t0, _)| t0.elapsed() >= WATCH_COALESCE) {
            let (_, b) = batch.take().unwrap();
            if out.unbounded_send(b).is_err() {
                return; // UI is gone
            }
        }
        let msg = match &batch {
            Some((t0, _)) => match rx.recv_timeout(WATCH_COALESCE.saturating_sub(t0.elapsed())) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return,
            },
            None => match rx.recv() {
                Ok(m) => m,
                Err(_) => return,
            },
        };
        match msg {
            WatchMsg::Stop => return,
            WatchMsg::Set(dirs) => retarget_watches(&mut watcher, &mut watched, dirs, &covered),
            WatchMsg::Event(Ok(ev)) => {
                if matches!(ev.kind, notify::EventKind::Access(_)) {
                    continue;
                }
                for p in ev.paths {
                    // Finder's view-settings droppings aren't worth a re-list.
                    if p.file_name().is_some_and(|n| n == ".DS_Store") {
                        continue;
                    }
                    let parent = p.parent();
                    let hits: Vec<PathBuf> = watched
                        .iter()
                        .filter(|(_, canon)| Some(canon.as_path()) == parent || **canon == p)
                        .map(|(shown, _)| shown.clone())
                        .collect();
                    if hits.is_empty() {
                        continue;
                    }
                    let (_, b) = batch.get_or_insert_with(|| (Instant::now(), FsBatch::default()));
                    b.dirs.extend(hits);
                    b.paths.push(p);
                }
            }
            WatchMsg::Event(Err(_)) => {}
        }
    }
}

/// Point the watcher at exactly `dirs` (one FSEvents stream restart, and only
/// if something changed).
fn retarget_watches(
    watcher: &mut notify::RecommendedWatcher,
    watched: &mut HashMap<PathBuf, PathBuf>,
    dirs: Vec<PathBuf>,
    covered: &Mutex<HashSet<PathBuf>>,
) {
    use notify::Watcher;
    let want: HashSet<PathBuf> = dirs.into_iter().collect();
    let gone: Vec<PathBuf> = watched.keys().filter(|d| !want.contains(*d)).cloned().collect();
    let new: Vec<PathBuf> = want.iter().filter(|d| !watched.contains_key(*d)).cloned().collect();
    if gone.is_empty() && new.is_empty() {
        return;
    }
    let mut cov = covered.lock().unwrap();
    let mut paths = watcher.paths_mut();
    for d in gone {
        cov.remove(&d);
        if let Some(canon) = watched.remove(&d) {
            // Two panes can show one folder under different spellings.
            if !watched.values().any(|c| *c == canon) {
                let _ = paths.remove(&canon);
            }
        }
    }
    for d in new {
        if is_network_path(&d) {
            continue;
        }
        let Ok(canon) = d.canonicalize() else { continue };
        let already = watched.values().any(|c| *c == canon);
        if already || paths.add(&canon, notify::RecursiveMode::NonRecursive).is_ok() {
            // Cloud folders also keep polling: providers can add files
            // without any event we'd see.
            if cloud_kind(&d).is_none() {
                cov.insert(d.clone());
            }
            watched.insert(d, canon);
        }
    }
    // Errors only when nothing is left to watch.
    let _ = paths.commit();
}

/// Whether `dir` lives on a network mount (SMB/AFP/NFS/WebDAV…). Only
/// `/Volumes`, `/Network` and `/net` can hold one, so other paths skip the
/// `statfs`; a mount we can't `statfs` is treated as network (i.e. polled).
fn is_network_path(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    if !["/Volumes/", "/Network/", "/net/"].iter().any(|r| dir.starts_with(r)) {
        return false;
    }
    let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return true;
    };
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return true;
    }
    st.f_flags & libc::MNT_LOCAL as u32 == 0
}

/// Sort a directory listing in place. Optional folder priority stays the same
/// in either direction, and ties on metadata use ascending natural names.
pub(crate) fn sort_entries(entries: &mut [Entry], key: SortKey, asc: bool, folders_first: bool) {
    use std::cmp::Reverse;
    fn by<K: Ord>(
        entries: &mut [Entry],
        asc: bool,
        folder_rank: impl Fn(&Entry) -> bool,
        primary: impl Fn(&Entry) -> K,
    ) {
        if asc {
            entries.sort_by_cached_key(|e| (folder_rank(e), primary(e), NatKey::new(&e.name)));
        } else {
            entries.sort_by_cached_key(|e| (folder_rank(e), Reverse(primary(e)), NatKey::new(&e.name)));
        }
    }
    let folder_rank = |e: &Entry| folders_first && !e.is_dir;
    // NatKey includes the original name as a final deterministic tie-breaker.
    match key {
        SortKey::Name if !asc => {
            entries.sort_by_cached_key(|e| (folder_rank(e), Reverse(NatKey::new(&e.name))));
        }
        SortKey::None | SortKey::Name => {
            entries.sort_by_cached_key(|e| (folder_rank(e), NatKey::new(&e.name)));
        }
        SortKey::Kind => by(entries, asc, folder_rank, |e| kind_label(&e.name, e.is_dir).to_lowercase()),
        SortKey::Modified => by(entries, asc, folder_rank, |e| e.modified),
        SortKey::Created => by(entries, asc, folder_rank, |e| e.created),
        SortKey::Size => by(entries, asc, folder_rank, |e| e.size),
    }
}

/// Where a tab's selection anchor should land after its folder is re-listed.
#[derive(Debug, PartialEq)]
pub(crate) enum AnchorFallback {
    /// Still there (or not something we can place): leave it alone.
    Keep,
    /// It vanished: move to this index of the *previous* listing.
    Move(usize),
    /// It vanished and nothing near it survived.
    Clear,
}

/// Pick the anchor's fate after a reload (pure, so it's testable). `old` is the
/// previous listing in display order and `exists` says whether a name is in the
/// new one. A vanished anchor falls back to the nearest surviving row *before*
/// it — so deleting with the keyboard walks up the list — else the nearest one
/// after it.
pub(crate) fn fallback_anchor(old: &[PathBuf], anchor: &Path, exists: impl Fn(&Path) -> bool) -> AnchorFallback {
    if exists(anchor) {
        return AnchorFallback::Keep;
    }
    let Some(at) = old.iter().position(|n| n == anchor) else {
        return AnchorFallback::Keep;
    };
    let before = (0..at).rev().find(|&i| exists(&old[i]));
    match before.or_else(|| (at + 1..old.len()).find(|&i| exists(&old[i]))) {
        Some(i) => AnchorFallback::Move(i),
        None => AnchorFallback::Clear,
    }
}
