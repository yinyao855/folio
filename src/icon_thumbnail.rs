//! Small content previews shared by local Icon grids and Gallery filmstrips.
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use gpui::{
    canvas, div, img, prelude::*, px, AnyElement, App, Context, ImageSource, ObjectFit,
    RenderImage, WeakEntity,
};

use crate::app::Folio;
use crate::macos::{cloud_badged_icon, icon_element_sized};
use crate::model::{CloudSync, Entry};

const MAX_PENDING: usize = 4;
const CACHE_CAPACITY: usize = 256;

pub(crate) fn eligible(path: &Path, is_dir: bool) -> bool {
    !is_dir
        && !path.extension().is_some_and(|ext| {
            [
                "app",
                "bundle",
                "framework",
                "zip",
                "tar",
                "gz",
                "tgz",
                "bz2",
                "tbz",
                "tbz2",
                "xz",
                "txz",
                "zst",
                "rar",
                "7z",
                "dmg",
                "iso",
                "pkg",
            ]
            .iter()
            .any(|skip| ext.eq_ignore_ascii_case(skip))
        })
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub(crate) struct ThumbnailKey {
    path: PathBuf,
    modified: Option<SystemTime>,
    size: u64,
}

impl ThumbnailKey {
    pub(crate) fn new(path: &Path, entry: &Entry) -> Self {
        Self {
            path: path.to_owned(),
            modified: entry.modified,
            size: entry.size,
        }
    }
}

type Thumbnail = Option<Arc<RenderImage>>;

#[derive(Default)]
pub(crate) struct IconThumbnails {
    // Cache negative results as well. A new listing stamp makes edits eligible again.
    ready: HashMap<ThumbnailKey, Thumbnail>,
    order: VecDeque<ThumbnailKey>,
    pending: HashSet<ThumbnailKey>,
    waiting: HashSet<WeakEntity<Folio>>,
}
impl gpui::Global for IconThumbnails {}

impl IconThumbnails {
    pub(crate) fn reserve(&mut self, key: &ThumbnailKey) -> bool {
        !self.ready.contains_key(key)
            && self.pending.len() < MAX_PENDING
            && self.pending.insert(key.clone())
    }

    pub(crate) fn complete(&mut self, key: ThumbnailKey, image: Thumbnail) -> Thumbnail {
        self.pending.remove(&key);
        self.order.push_back(key.clone());
        self.ready.insert(key, image);
        if self.order.len() > CACHE_CAPACITY {
            self.order
                .pop_front()
                .and_then(|old| self.ready.remove(&old))
                .flatten()
        } else {
            None
        }
    }

    fn request(key: ThumbnailKey, view: WeakEntity<Folio>, cx: &mut App) {
        let cache = cx.global_mut::<Self>();
        if cache.ready.contains_key(&key) {
            return;
        }
        cache.waiting.insert(view);
        // Only visible misses compete for the next free slot. Scrolling past
        // thousands of files never leaves a backlog of obsolete requests.
        if !cache.reserve(&key) {
            return;
        }
        cx.spawn(async move |cx| {
            let path = key.path.clone();
            let image = cx
                .background_spawn(async move {
                    if path.is_file() {
                        objc2::rc::autoreleasepool(|_| crate::preview::ql_thumbnail(&path, 192.))
                    } else {
                        None
                    }
                })
                .await;
            let _ = cx.update(|cx| {
                let cache = cx.global_mut::<Self>();
                let evicted = cache.complete(key, image);
                for view in std::mem::take(&mut cache.waiting) {
                    if let Some(view) = view.upgrade() {
                        cx.notify(view.entity_id());
                    }
                }
                if let Some(image) = evicted {
                    cx.drop_image(image, None);
                }
            });
        })
        .detach();
    }
}

pub(crate) fn file_icon(
    path: &Path,
    entry: &Entry,
    local: bool,
    cloud: CloudSync,
    size: f32,
    cx: &Context<Folio>,
) -> AnyElement {
    let fallback = || icon_element_sized(path, entry.is_dir, size);
    if !local || cloud != CloudSync::Local || !entry.loaded || !eligible(path, entry.is_dir) {
        return cloud_badged_icon(fallback(), cloud, 16.);
    }
    let key = ThumbnailKey::new(path, entry);
    match cx.global::<IconThumbnails>().ready.get(&key) {
        Some(Some(image)) => img(ImageSource::Render(image.clone()))
            .w(px(size))
            .h(px(size))
            .rounded_sm()
            .object_fit(ObjectFit::Contain)
            .into_any_element(),
        Some(None) => fallback(),
        None => {
            let view = cx.weak_entity();
            div()
                .relative()
                .w(px(size))
                .h(px(size))
                .child(fallback())
                .child(
                    canvas(
                        move |bounds, window, cx| {
                            if bounds.intersects(&window.content_mask().bounds) {
                                IconThumbnails::request(key, view, cx);
                            }
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .inset_0(),
                )
                .into_any_element()
        }
    }
}
