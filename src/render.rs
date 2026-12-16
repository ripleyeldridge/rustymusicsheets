use crate::{document, model::Paths, storage::Library};
use crossbeam_channel::{bounded, Receiver};
use eframe::egui::{self, ColorImage, TextureHandle};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct PageKey {
    pub hash: String,
    pub page: u32,
    pub pixels: u32,
}

impl PageKey {
    fn same_page(&self, other: &Self) -> bool {
        self.hash == other.hash && self.page == other.page
    }
}

#[derive(Clone)]
struct Request {
    key: PageKey,
    id: u64,
    cancel: Arc<AtomicBool>,
    queued: Instant,
}

#[derive(Default)]
struct Jobs {
    queue: VecDeque<Request>,
    active: Option<Request>,
    stopping: bool,
}

struct Rendered {
    request: Request,
    result: Result<ColorImage, String>,
    queue_time: Duration,
    render_time: Duration,
}

/// Session-only aggregate timings. No document names, paths or content are recorded.
#[derive(Clone, Default, Debug)]
pub struct RenderStats {
    pub completed: u64,
    pub cancelled: u64,
    pub cache_hits: u64,
    pub fallback_hits: u64,
    pub last_queue: Duration,
    pub last_render: Duration,
    pub last_upload: Duration,
}

pub struct PageRenderer {
    jobs: Arc<(Mutex<Jobs>, Condvar)>,
    rx: Receiver<Rendered>,
    ready: Vec<Rendered>,
    worker: Option<JoinHandle<()>>,
    serial: u64,
    pending: HashMap<PageKey, Request>,
    textures: HashMap<PageKey, TextureHandle>,
    failures: HashMap<PageKey, String>,
    order: VecDeque<PageKey>,
    protected: Vec<PageKey>,
    forward: Vec<PageKey>,
    // Latch the first raster's aspect ratio; later rounding must never move ink.
    aspects: HashMap<(String, u32), f32>,
    bytes: usize,
    stats: RenderStats,
}

pub const CACHE_BYTES: usize = 128 * 1024 * 1024;
pub const CACHE_PAGES: usize = 12;
const QUEUE_LIMIT: usize = 8;
const PREVIEW_PIXELS: u32 = 768;

impl PageRenderer {
    pub fn new(paths: Paths, ctx: egui::Context) -> Self {
        let jobs = Arc::new((Mutex::new(Jobs::default()), Condvar::new()));
        let shared = jobs.clone();
        let (results, rx) = bounded(4);
        let worker = std::thread::spawn(move || {
            // A worker-owned connection avoids WAL/setup/migration checks per page.
            // Resolve the path for every request: library folder relocation is supported.
            let mut library = None;
            loop {
                let request = {
                    let (lock, wake) = &*shared;
                    let mut jobs = lock.lock().unwrap();
                    while jobs.queue.is_empty() && !jobs.stopping {
                        jobs = wake.wait(jobs).unwrap();
                    }
                    if jobs.stopping {
                        break;
                    }
                    let request = jobs.queue.pop_front().unwrap();
                    jobs.active = Some(request.clone());
                    request
                };
                let started = Instant::now();
                let result = (|| -> anyhow::Result<ColorImage> {
                    if request.cancel.load(Ordering::Relaxed) {
                        anyhow::bail!("Render cancelled");
                    }
                    if library.is_none() {
                        library = Some(Library::open(&paths)?);
                    }
                    let path = library
                        .as_ref()
                        .unwrap()
                        .pdf_path(&paths, &request.key.hash)?;
                    let image = document::render(
                        &path,
                        request.key.page,
                        request.key.pixels,
                        &request.cancel,
                    )?;
                    Ok(ColorImage::from_rgba_unmultiplied(
                        [image.width() as usize, image.height() as usize],
                        image.as_raw(),
                    ))
                })()
                .map_err(|e| format!("{e:#}"));
                let done = Rendered {
                    queue_time: started.duration_since(request.queued),
                    render_time: started.elapsed(),
                    request,
                    result,
                };
                // Keep active set until the bounded completion channel accepts it.
                // Drop disconnects the receiver before joining this worker.
                if results.send(done).is_err() {
                    break;
                }
                shared.0.lock().unwrap().active = None;
                ctx.request_repaint();
            }
        });
        Self {
            jobs,
            rx,
            ready: Vec::new(),
            worker: Some(worker),
            serial: 0,
            pending: HashMap::new(),
            textures: HashMap::new(),
            failures: HashMap::new(),
            order: VecDeque::new(),
            protected: Vec::new(),
            forward: Vec::new(),
            aspects: HashMap::new(),
            bytes: 0,
            stats: RenderStats::default(),
        }
    }

    /// Source/workspace invalidation, not ordinary viewport navigation.
    pub fn invalidate_requests(&mut self) {
        let mut jobs = self.jobs.0.lock().unwrap();
        for request in self.pending.values() {
            request.cancel.store(true, Ordering::Relaxed);
        }
        jobs.queue.clear();
        self.stats.cancelled += self.pending.len() as u64;
        self.pending.clear();
        self.ready.clear();
        self.protected.clear();
        self.forward.clear();
        self.failures.clear();
    }

    /// Replace obsolete queued work, preserving useful in-flight prefetch.
    /// Keys are ordered: visible spread, forward lookahead, backward lookahead.
    pub fn set_view(&mut self, visible: &[PageKey], lookahead: &[PageKey]) {
        let active = self.jobs.0.lock().unwrap().active.clone();
        let mut wanted = Vec::new();
        for key in visible {
            if !self.has_page(key)
                && key.pixels > PREVIEW_PIXELS
                && !active.as_ref().is_some_and(|r| {
                    r.key.same_page(key)
                        && r.key.pixels >= key.pixels
                        && !r.cancel.load(Ordering::Relaxed)
                })
            {
                wanted.push(PageKey {
                    pixels: PREVIEW_PIXELS.min(key.pixels),
                    ..key.clone()
                });
            }
        }
        wanted.extend_from_slice(visible);
        // Worst-case square RGBA estimates keep lookahead inside the byte budget.
        let mut budget: usize = visible.iter().map(|key| self.page_cost(key)).sum();
        for key in lookahead {
            let bytes = self.page_cost(key);
            if budget.saturating_add(bytes) <= CACHE_BYTES {
                wanted.push(key.clone());
                budget += bytes;
            }
        }
        self.protected = wanted.clone();
        let last_visible = visible.iter().map(|k| k.page).max().unwrap_or(0);
        self.forward = lookahead
            .iter()
            .filter(|k| k.page > last_visible && wanted.contains(k))
            .cloned()
            .collect();
        let missing_visible = visible.iter().any(|key| !self.has_page(key));
        let jobs = self.jobs.clone();
        let mut state = jobs.0.lock().unwrap();
        // Reorder useful queued requests without resetting their IDs or wait times.
        let mut queued: HashMap<_, _> = state
            .queue
            .drain(..)
            .map(|request| (request.key.clone(), request))
            .collect();
        for request in queued.values() {
            self.pending.remove(&request.key);
        }
        if let Some(active) = &state.active {
            if missing_visible
                && !wanted.iter().any(|k| k.same_page(&active.key))
                && !active.cancel.swap(true, Ordering::Relaxed)
            {
                self.pending.remove(&active.key);
                self.stats.cancelled += 1;
            }
        }
        for key in wanted {
            let reuse = queued.remove(&key);
            self.enqueue_reusing(&mut state, key, reuse);
        }
        jobs.1.notify_one();
    }

    fn enqueue(&mut self, jobs: &mut Jobs, key: PageKey) {
        self.enqueue_reusing(jobs, key, None);
    }

    fn enqueue_reusing(&mut self, jobs: &mut Jobs, key: PageKey, reuse: Option<Request>) {
        if jobs.queue.len() >= QUEUE_LIMIT
            || self
                .textures
                .keys()
                .any(|k| k.same_page(&key) && k.pixels >= key.pixels)
            || self.pending.values().any(|r| {
                r.key.same_page(&key)
                    && r.key.pixels >= key.pixels
                    && !r.cancel.load(Ordering::Relaxed)
            })
            || self.failures.contains_key(&key)
        {
            return;
        }
        let request = reuse.unwrap_or_else(|| {
            self.serial += 1;
            Request {
                key: key.clone(),
                id: self.serial,
                cancel: Arc::new(AtomicBool::new(false)),
                queued: Instant::now(),
            }
        });
        self.pending.insert(key, request.clone());
        jobs.queue.push_back(request);
    }

    pub fn request(&mut self, key: PageKey) {
        let jobs = self.jobs.clone();
        self.enqueue(&mut jobs.0.lock().unwrap(), key);
        jobs.1.notify_one();
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        // At most one texture submission per frame, including background prefetch.
        // Stale/cancelled completions do not consume the upload allowance.
        while self.ready.len() < 4 {
            let Ok(done) = self.rx.try_recv() else { break };
            self.ready.push(done);
        }
        while !self.ready.is_empty() {
            let index = self
                .ready
                .iter()
                .enumerate()
                .min_by_key(|(_, done)| {
                    self.protected
                        .iter()
                        .position(|key| key == &done.request.key)
                        .unwrap_or(usize::MAX)
                })
                .unwrap()
                .0;
            let done = self.ready.remove(index);
            let request = done.request;
            if self.pending.get(&request.key).map(|r| r.id) != Some(request.id) {
                continue;
            }
            self.pending.remove(&request.key);
            if request.cancel.load(Ordering::Relaxed) {
                continue;
            }
            self.stats.completed += 1;
            self.stats.last_queue = done.queue_time;
            self.stats.last_render = done.render_time;
            match done.result {
                Ok(image) => {
                    let start = Instant::now();
                    self.insert(ctx, request.key, image);
                    self.stats.last_upload = start.elapsed();
                    ctx.request_repaint();
                    break;
                }
                Err(error) => {
                    if self.failures.len() >= 32 {
                        self.failures.clear();
                    }
                    self.failures.insert(request.key, error);
                }
            }
        }
        if !self.rx.is_empty() || !self.ready.is_empty() {
            ctx.request_repaint();
        }
    }

    fn remove_texture(&mut self, key: &PageKey) {
        if let Some(texture) = self.textures.remove(key) {
            self.bytes -= texture.size()[0] * texture.size()[1] * 4;
        }
        self.order.retain(|old| old != key);
    }

    fn insert(&mut self, ctx: &egui::Context, key: PageKey, image: ColorImage) {
        let bytes = image.pixels.len() * 4;
        if bytes > CACHE_BYTES {
            return;
        }
        if self.aspects.len() >= 128 {
            self.aspects.retain(|(hash, page), _| {
                self.protected
                    .iter()
                    .any(|k| &k.hash == hash && k.page == *page)
            });
        }
        self.aspects
            .entry((key.hash.clone(), key.page))
            .or_insert(image.size[0] as f32 / image.size[1] as f32);
        // Keep one high-quality variant per page; a preview never replaces sharper ink.
        if self
            .textures
            .keys()
            .any(|k| k.same_page(&key) && k.pixels > key.pixels)
        {
            return;
        }
        let variants: Vec<_> = self
            .textures
            .keys()
            .filter(|k| k.same_page(&key))
            .cloned()
            .collect();
        for old in variants {
            self.remove_texture(&old);
        }
        while cache_over_limit(self.textures.len() + 1, self.bytes + bytes) {
            let old = self
                .order
                .iter()
                .find(|old| !self.protected.iter().any(|k| k.same_page(old)))
                .or_else(|| {
                    // An obsolete completion must not evict the visible/next spread.
                    self.protected
                        .iter()
                        .any(|k| k.same_page(&key))
                        .then(|| self.order.front())
                        .flatten()
                })
                .cloned();
            let Some(old) = old else { return };
            self.remove_texture(&old);
        }
        let texture = ctx.load_texture(
            format!("{}-{}-{}", key.hash, key.page, key.pixels),
            image,
            egui::TextureOptions::LINEAR,
        );
        self.textures.insert(key.clone(), texture);
        self.bytes += bytes;
        self.order.push_back(key);
    }

    #[cfg(test)]
    pub(crate) fn inject_test_texture(
        &mut self,
        ctx: &egui::Context,
        key: PageKey,
        size: [usize; 2],
    ) {
        self.insert(ctx, key, ColorImage::new(size, egui::Color32::WHITE));
    }

    fn has_page(&self, key: &PageKey) -> bool {
        self.textures.keys().any(|k| k.same_page(key))
    }

    fn page_cost(&self, key: &PageKey) -> usize {
        self.textures
            .iter()
            .filter(|(k, _)| k.same_page(key))
            .map(|(_, texture)| texture.size()[0] * texture.size()[1] * 4)
            .max()
            .unwrap_or(0)
            .max(estimate_bytes(key))
    }

    pub fn texture(&mut self, key: &PageKey) -> Option<TextureHandle> {
        let texture = self.textures.get(key)?.clone();
        self.order.retain(|old| old != key);
        self.order.push_back(key.clone());
        Some(texture)
    }

    pub fn best_texture(&mut self, key: &PageKey) -> Option<TextureHandle> {
        let best = self
            .textures
            .keys()
            .filter(|k| k.same_page(key))
            .max_by_key(|k| k.pixels)?
            .clone();
        self.stats.cache_hits += 1;
        self.stats.fallback_hits += u64::from(best.pixels < key.pixels);
        self.texture(&best)
    }

    pub fn aspect(&self, key: &PageKey) -> f32 {
        self.aspects
            .get(&(key.hash.clone(), key.page))
            .copied()
            .unwrap_or(std::f32::consts::FRAC_1_SQRT_2)
    }

    pub fn failure(&self, key: &PageKey) -> Option<&str> {
        self.failures.get(key).map(String::as_str)
    }

    pub fn retry(&mut self) {
        self.failures.clear();
    }

    pub fn cache_usage(&self) -> (usize, usize) {
        (self.textures.len(), self.bytes)
    }

    pub fn diagnostic_ui(&self, ui: &mut egui::Ui) {
        ui.collapsing("Rendering diagnostics", |ui| {
            ui.label(format!(
                "Forward pages ready: {}/{} · cache: {} pages / {:.1} MiB",
                self.ready_count(&self.forward),
                self.forward.len(),
                self.textures.len(),
                self.bytes as f64 / 1048576.0,
            ));
            ui.label(format!(
                "Completed: {} · cancelled: {} · cached displays: {} (preview: {})",
                self.stats.completed,
                self.stats.cancelled,
                self.stats.cache_hits,
                self.stats.fallback_hits,
            ));
            ui.label(format!(
                "Last queue: {:.1} ms · render/decode: {:.1} ms · texture submission: {:.1} ms",
                self.stats.last_queue.as_secs_f64() * 1000.0,
                self.stats.last_render.as_secs_f64() * 1000.0,
                self.stats.last_upload.as_secs_f64() * 1000.0,
            ));
            ui.small(
                "Session-only timings; texture submission excludes asynchronous GPU execution.",
            );
        });
    }

    pub fn stats(&self) -> &RenderStats {
        &self.stats
    }

    pub fn ready_count(&self, keys: &[PageKey]) -> usize {
        keys.iter()
            .filter(|key| {
                self.textures
                    .keys()
                    .any(|k| k.same_page(key) && k.pixels >= key.pixels)
            })
            .count()
    }
}

impl Drop for PageRenderer {
    fn drop(&mut self) {
        self.invalidate_requests();
        self.jobs.0.lock().unwrap().stopping = true;
        self.jobs.1.notify_one();
        let (_, empty) = bounded(0);
        let old = std::mem::replace(&mut self.rx, empty);
        drop(old);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn estimate_bytes(key: &PageKey) -> usize {
    (key.pixels as usize).saturating_pow(2).saturating_mul(4)
}

pub fn cache_over_limit(pages: usize, bytes: usize) -> bool {
    pages > CACHE_PAGES || bytes > CACHE_BYTES
}

/// Shared geometry for preview, refinement and annotation hit testing.
pub fn display_size(
    available: egui::Vec2,
    count: u32,
    aspect: f32,
    fit_width: bool,
    zoom: f32,
) -> egui::Vec2 {
    let width = ((available.x - 20.0) / count.max(1) as f32).max(64.0);
    let mut size = egui::vec2(width, width / aspect);
    if !fit_width {
        size *= ((available.y - 12.0).max(64.0) / size.y).min(1.0);
    }
    size * zoom
}

pub fn target_pixels(size: egui::Vec2, scale: f32, gpu_limit: usize) -> u32 {
    let limit = (gpu_limit as u32).clamp(1, 2560);
    let desired = (size.max_elem() * scale).ceil() as u32;
    desired
        .max(1024)
        .div_ceil(512)
        .saturating_mul(512)
        .min(limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(page: u32, pixels: u32) -> PageKey {
        PageKey {
            hash: "generated".into(),
            page,
            pixels,
        }
    }

    // Stop the idle worker before scheduling: interleavings are driven explicitly.
    fn fixture() -> (PageRenderer, egui::Context) {
        let root = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let paths = Paths {
            data: root.path().join("data"),
            config: root.path().join("config"),
            cache: root.path().join("cache"),
            music: None,
        };
        let mut renderer = PageRenderer::new(paths, ctx.clone());
        renderer.jobs.0.lock().unwrap().stopping = true;
        renderer.jobs.1.notify_one();
        renderer.worker.take().unwrap().join().unwrap();
        renderer.jobs.0.lock().unwrap().stopping = false;
        (renderer, ctx)
    }

    fn start(renderer: &mut PageRenderer) -> Request {
        let mut jobs = renderer.jobs.0.lock().unwrap();
        let request = jobs.queue.pop_front().unwrap();
        jobs.active = Some(request.clone());
        request
    }

    fn finish(renderer: &mut PageRenderer, request: Request, size: [usize; 2]) {
        renderer.jobs.0.lock().unwrap().active = None;
        renderer.ready.push(Rendered {
            request,
            result: Ok(ColorImage::new(size, egui::Color32::WHITE)),
            queue_time: Duration::ZERO,
            render_time: Duration::ZERO,
        });
    }

    #[test]
    fn prefetched_page_promotes_without_cancellation_or_duplicate_preview() {
        let (mut renderer, ctx) = fixture();
        renderer.request(key(1, 1536));
        let active = start(&mut renderer);
        for _ in 0..20 {
            renderer.set_view(&[key(1, 1536)], &[key(2, 1536), key(0, 1536)]);
            assert!(!active.cancel.load(Ordering::Relaxed));
            assert_eq!(renderer.pending[&key(1, 1536)].id, active.id);
            assert!(!renderer.pending.contains_key(&key(1, PREVIEW_PIXELS)));
        }
        finish(&mut renderer, active, [1024, 1536]);
        renderer.poll(&ctx);
        let serial = renderer.serial;
        renderer.set_view(&[key(1, 1536)], &[]);
        assert!(renderer.best_texture(&key(1, 1536)).is_some());
        assert_eq!(
            renderer.serial, serial,
            "Warm turn must not launch a helper"
        );
        assert_eq!(renderer.stats.completed, 1);
        assert_eq!(renderer.stats.cancelled, 0);
    }

    #[test]
    fn obsolete_active_work_is_preempted_without_poisoning_retries() {
        let (mut renderer, ctx) = fixture();
        renderer.request(key(0, 1536));
        let old = start(&mut renderer);
        renderer.set_view(
            &[key(8, 1536)],
            &[key(9, 1536), key(10, 1536), key(7, 1536)],
        );
        assert!(old.cancel.load(Ordering::Relaxed));
        let queued: Vec<_> = renderer
            .jobs
            .0
            .lock()
            .unwrap()
            .queue
            .iter()
            .map(|r| r.key.clone())
            .collect();
        assert_eq!(
            queued,
            [
                key(8, 768),
                key(8, 1536),
                key(9, 1536),
                key(10, 1536),
                key(7, 1536)
            ]
        );
        renderer.set_view(&[key(0, 1536)], &[]);
        let new_id = renderer.pending[&key(0, 1536)].id;
        assert_ne!(old.id, new_id);
        finish(&mut renderer, old, [10, 15]);
        renderer.poll(&ctx);
        assert_eq!(renderer.pending[&key(0, 1536)].id, new_id);
        assert!(renderer.failure(&key(0, 1536)).is_none());
        assert!(renderer.best_texture(&key(0, 1536)).is_none());
    }

    #[test]
    fn repeated_views_keep_queue_identity_and_promote_higher_resolution_work() {
        let (mut renderer, _) = fixture();
        renderer.set_view(&[key(0, 1536)], &[key(1, 1536)]);
        let ids: HashMap<_, _> = renderer
            .pending
            .iter()
            .map(|(key, r)| (key.clone(), r.id))
            .collect();
        let queued_at = renderer.pending[&key(0, 768)].queued;
        for _ in 0..20 {
            renderer.set_view(&[key(0, 1536)], &[key(1, 1536)]);
            for (key, id) in &ids {
                assert_eq!(renderer.pending[key].id, *id);
            }
            assert_eq!(renderer.pending[&key(0, 768)].queued, queued_at);
        }
        renderer.invalidate_requests();
        renderer.request(key(1, 2048));
        let active = start(&mut renderer);
        renderer.set_view(&[key(1, 1024)], &[]);
        assert!(!active.cancel.load(Ordering::Relaxed));
        assert_eq!(renderer.pending.len(), 1);
        assert!(renderer.jobs.0.lock().unwrap().queue.is_empty());
    }

    #[test]
    fn spread_priorities_queue_saturation_and_memory_budget_are_bounded() {
        let (mut renderer, _) = fixture();
        for page in 0..40 {
            renderer.request(key(page, 2560));
        }
        assert_eq!(renderer.pending.len(), QUEUE_LIMIT);
        renderer.set_view(
            &[key(20, 2560), key(21, 2560)],
            &(22..40).map(|p| key(p, 2560)).collect::<Vec<_>>(),
        );
        let jobs = renderer.jobs.0.lock().unwrap();
        let pages: Vec<_> = jobs.queue.iter().map(|r| r.key.clone()).collect();
        assert_eq!(
            &pages[..4],
            &[key(20, 768), key(21, 768), key(20, 2560), key(21, 2560)]
        );
        assert!(jobs.queue.len() <= QUEUE_LIMIT);
        assert!(renderer.pending.len() <= QUEUE_LIMIT);
        assert!(
            renderer
                .protected
                .iter()
                .filter(|k| k.pixels == 2560)
                .map(estimate_bytes)
                .sum::<usize>()
                <= CACHE_BYTES
        );
    }

    #[test]
    fn refinement_preserves_geometry_and_only_correct_page_can_fall_back() {
        let (mut renderer, ctx) = fixture();
        renderer.insert(
            &ctx,
            key(0, 768),
            ColorImage::new([513, 768], egui::Color32::WHITE),
        );
        let aspect = renderer.aspect(&key(0, 1536));
        let size = display_size(egui::vec2(1400.0, 850.0), 1, aspect, false, 1.0);
        assert!(renderer.best_texture(&key(0, 1536)).is_some());
        assert!(renderer.best_texture(&key(1, 1536)).is_none());
        assert!(renderer
            .best_texture(&PageKey {
                hash: "another".into(),
                ..key(0, 1536)
            })
            .is_none());
        renderer.insert(
            &ctx,
            key(0, 1536),
            ColorImage::new([1025, 1536], egui::Color32::WHITE),
        );
        assert_eq!(aspect, renderer.aspect(&key(0, 1536)));
        assert_eq!(
            size,
            display_size(
                egui::vec2(1400.0, 850.0),
                1,
                renderer.aspect(&key(0, 1536)),
                false,
                1.0
            )
        );
        assert_eq!(renderer.cache_usage(), (1, 1025 * 1536 * 4));
        let serial = renderer.serial;
        renderer.set_view(&[key(0, 1024)], &[]);
        assert_eq!(
            renderer.serial, serial,
            "Sharper cached page satisfies lower target"
        );
        assert_eq!(
            target_pixels(size, 1.0, 4096),
            1024,
            "Fit-height must not render viewport width"
        );
        assert_eq!(target_pixels(size * 3.0, 2.0, 2048), 2048);
        assert_eq!(target_pixels(egui::vec2(1600.0, 2000.0), 1.0, 2000), 2000);
    }

    #[test]
    fn upload_prioritizes_visible_page_and_submits_only_one_per_poll() {
        let (mut renderer, ctx) = fixture();
        renderer.request(key(0, 512));
        let background = start(&mut renderer);
        finish(&mut renderer, background, [100, 150]);
        renderer.request(key(1, 512));
        let foreground = start(&mut renderer);
        finish(&mut renderer, foreground, [100, 150]);
        renderer.set_view(&[key(1, 512)], &[]);
        renderer.poll(&ctx);
        assert!(renderer.texture(&key(1, 512)).is_some());
        assert!(renderer.texture(&key(0, 512)).is_none());
        assert_eq!(renderer.ready.len(), 1);
        renderer.poll(&ctx);
        assert!(renderer.texture(&key(0, 512)).is_some());
    }

    #[test]
    fn invalidation_rejects_completed_and_active_stale_work() {
        let (mut renderer, ctx) = fixture();
        renderer.request(key(0, 512));
        let active = start(&mut renderer);
        renderer.invalidate_requests();
        renderer.request(key(0, 512));
        let new_id = renderer.pending[&key(0, 512)].id;
        finish(&mut renderer, active, [100, 150]);
        renderer.poll(&ctx);
        assert!(renderer.texture(&key(0, 512)).is_none());
        assert_eq!(renderer.pending[&key(0, 512)].id, new_id);
        assert_eq!(renderer.stats.completed, 0);
    }

    #[test]
    fn cache_evicts_unprotected_pages_before_visible_and_forward_pages() {
        let (mut renderer, ctx) = fixture();
        renderer.protected = vec![key(0, 512), key(1, 512)];
        for page in 0..30 {
            renderer.insert(
                &ctx,
                key(page, 512),
                ColorImage::new([100, 150], egui::Color32::WHITE),
            );
        }
        assert!(renderer.texture(&key(0, 512)).is_some());
        assert!(renderer.texture(&key(1, 512)).is_some());
        assert_eq!(renderer.cache_usage().0, CACHE_PAGES);
        renderer.protected = (0..CACHE_PAGES as u32).map(|page| key(page, 512)).collect();
        for page in 0..CACHE_PAGES as u32 {
            renderer.insert(
                &ctx,
                key(page, 512),
                ColorImage::new([100, 150], egui::Color32::WHITE),
            );
        }
        renderer.insert(
            &ctx,
            key(100, 512),
            ColorImage::new([100, 150], egui::Color32::WHITE),
        );
        assert!(renderer.texture(&key(100, 512)).is_none());
        assert!(renderer.texture(&key(0, 512)).is_some());
    }
}
