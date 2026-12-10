//! Headless Mermaid diagram parsing, PNG rasterization, LRU caching, and single-flight scheduling
//! powered by `merman`.
//!
//! Completely UI-framework-agnostic: produces raw PNG bytes + logical pixel dimensions so any
//! frontend (GPUI, Rune, etc.) can wrap them into its native image type.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{LazyLock, Mutex};

use merman::{
    OperationControl, PngRequest, RenderOutput, RenderRequest, Renderer, SvgRequest,
    diagram_theme::{DiagramTheme, DiagramThemeCompiler, ThemePreset},
    svg::export::{NativeFontContext, NativeFontOptions, RasterOptions},
};

pub const MAX_CACHE_ENTRIES: usize = 64;
pub const MAX_PARSE_CACHE_ENTRIES: usize = 256;
const RENDER_SCALE: f32 = 2.0;

pub type DiagramCacheKey = (u64, bool);

/// Headless rasterized Mermaid PNG output with logical CSS-pixel dimensions.
#[derive(Debug, Clone)]
pub struct RenderedMermaidPng {
    pub png_bytes: Vec<u8>,
    pub logical_width: f32,
    pub logical_height: f32,
}

/// Generic cache entry for an asynchronously rendered Mermaid diagram.
#[derive(Clone)]
pub enum DiagramCacheEntry<T> {
    Pending,
    Ready(T),
    Failed(String),
}

/// Result of querying a diagram cache before deciding whether to schedule rendering.
pub enum DiagramLookup<T> {
    Hit(DiagramCacheEntry<T>),
    ShouldSpawn,
}

/// Simple bounded LRU cache backed by a monotonic access counter.
pub struct BoundedLruCache<K, V> {
    capacity: usize,
    clock: u64,
    entries: HashMap<K, (V, u64)>,
}

impl<K, V> BoundedLruCache<K, V>
where
    K: Eq + Hash + Clone,
{
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            clock: 0,
            entries: HashMap::with_capacity(capacity),
        }
    }

    pub fn get(&mut self, key: &K) -> Option<&V> {
        let entry = self.entries.get_mut(key)?;
        self.clock = self.clock.wrapping_add(1);
        entry.1 = self.clock;
        Some(&entry.0)
    }

    pub fn insert(&mut self, key: K, value: V) {
        if self.capacity == 0 {
            return;
        }
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;
        if let Some(slot) = self.entries.get_mut(&key) {
            *slot = (value, tick);
            return;
        }
        while self.entries.len() >= self.capacity {
            let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, last_used))| *last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.entries.remove(&oldest_key);
        }
        self.entries.insert(key, (value, tick));
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    /// Remove `key` if `predicate` holds for its value.
    pub fn remove_if(&mut self, key: &K, predicate: impl FnOnce(&V) -> bool) {
        if self
            .entries
            .get(key)
            .is_some_and(|(value, _)| predicate(value))
        {
            self.entries.remove(key);
        }
    }
}

/// One diagram waiting to be rasterized.
pub struct RenderJob {
    pub key: DiagramCacheKey,
    pub source: String,
    pub is_dark: bool,
}

/// Single-flight render scheduler: at most one diagram rasterizes at a time and only the
/// newest waiting request is kept. A diagram streaming in line by line (each prefix that
/// parses is a new cache key) then renders its latest state instead of every prefix,
/// and the intermediate keys do not push finished diagrams out of the LRU.
#[derive(Default)]
pub struct RenderQueue {
    busy: bool,
    waiting: Option<RenderJob>,
}

impl RenderQueue {
    /// Submit `job`: returns it back when it should start now, and the key of a waiting
    /// job it displaced (whose `Pending` entry must be dropped so it is requested again
    /// the next time it is still on screen).
    pub fn submit(&mut self, job: RenderJob) -> (Option<RenderJob>, Option<DiagramCacheKey>) {
        if !self.busy {
            self.busy = true;
            return (Some(job), None);
        }
        let displaced = self.waiting.replace(job).map(|old| old.key);
        (None, displaced)
    }

    /// The running job finished: returns the next one to run (staying busy), if any.
    pub fn finish(&mut self) -> Option<RenderJob> {
        let next = self.waiting.take();
        self.busy = next.is_some();
        next
    }

    /// Abort the current render session (e.g., task cancelled / window closed), returning
    /// any waiting job's key so callers can clear its `Pending` entry.
    pub fn abort(&mut self) -> Option<DiagramCacheKey> {
        self.busy = false;
        self.waiting.take().map(|job| job.key)
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }
}

struct ThemeCache {
    light: Option<DiagramTheme>,
    dark: Option<DiagramTheme>,
}

static MERMAN_RENDERER: LazyLock<Renderer> = LazyLock::new(Renderer::new);

static MERMAN_THEMES: LazyLock<ThemeCache> = LazyLock::new(|| {
    let compiler = DiagramThemeCompiler::default();
    ThemeCache {
        light: compiler.compile_preset(ThemePreset::EditorLight).ok(),
        dark: compiler.compile_preset(ThemePreset::EditorDark).ok(),
    }
});

static MERMAN_FONTS: LazyLock<Option<NativeFontContext>> = LazyLock::new(|| {
    match NativeFontOptions::default()
        .with_system_fonts(true)
        .load(&OperationControl::new())
    {
        Ok(ctx) => Some(ctx),
        Err(err) => {
            tracing::warn!("Failed to load system fonts for Merman: {err}");
            None
        }
    }
});

static PARSE_CACHE: LazyLock<Mutex<BoundedLruCache<u64, bool>>> =
    LazyLock::new(|| Mutex::new(BoundedLruCache::new(MAX_PARSE_CACHE_ENTRIES)));

pub fn hash_source(source: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    source.hash(&mut hasher);
    hasher.finish()
}

pub fn lookup_or_mark_pending<T: Clone>(
    cache: &Mutex<BoundedLruCache<DiagramCacheKey, DiagramCacheEntry<T>>>,
    key: DiagramCacheKey,
) -> DiagramLookup<T> {
    let mut guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(entry) = guard.get(&key) {
        DiagramLookup::Hit(entry.clone())
    } else {
        guard.insert(key, DiagramCacheEntry::Pending);
        DiagramLookup::ShouldSpawn
    }
}

pub fn can_parse_mermaid(source: &str) -> bool {
    can_parse_mermaid_cached(&PARSE_CACHE, source, parse_mermaid_semantic)
}

pub fn can_parse_mermaid_cached(
    cache: &Mutex<BoundedLruCache<u64, bool>>,
    source: &str,
    parser: impl FnOnce(&str) -> bool,
) -> bool {
    if source.trim().is_empty() {
        return false;
    }
    let hash = hash_source(source);
    {
        let mut guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(&cached) = guard.get(&hash) {
            return cached;
        }
    }
    let parsed = parser(source);
    {
        let mut guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(hash, parsed);
    }
    parsed
}

pub fn parse_mermaid_semantic(source: &str) -> bool {
    matches!(
        MERMAN_RENDERER.parse_semantic(source, OperationControl::new()),
        Ok(Some(_))
    )
}

pub fn render_mermaid_png_result(
    source: &str,
    is_dark: bool,
) -> Result<RenderedMermaidPng, String> {
    let control = OperationControl::new();
    let mut raster_options = RasterOptions {
        scale: RENDER_SCALE,
        ..Default::default()
    };
    if let Some(fonts) = MERMAN_FONTS.as_ref() {
        raster_options = raster_options.with_font_context(fonts.for_operation(&control));
    }

    let mut request = RenderRequest::png(
        source,
        control,
        PngRequest {
            svg: SvgRequest::default(),
            options: raster_options,
        },
    );

    let theme = if is_dark {
        MERMAN_THEMES.dark.clone()
    } else {
        MERMAN_THEMES.light.clone()
    };
    if let Some(theme) = theme {
        request = request.with_theme(theme);
    }

    let output = match MERMAN_RENDERER.render(request) {
        Ok(RenderOutput::Png(Some(out))) => out,
        Ok(_) => return Err("renderer returned no PNG output".to_string()),
        Err(err) => {
            tracing::warn!("Merman failed to render Mermaid diagram: {err}");
            return Err(err.to_string());
        }
    };

    let plan = output.plan();
    let scale = (plan.effective_scale as f32).max(1.0);
    let logical_width = (plan.width_px as f32 / scale).max(1.0);
    let logical_height = (plan.height_px as f32 / scale).max(1.0);

    Ok(RenderedMermaidPng {
        png_bytes: output.bytes().to_vec(),
        logical_width,
        logical_height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_queue_runs_one_job_and_keeps_only_the_newest_waiting() {
        let job = |n: u64| RenderJob {
            key: (n, false),
            source: format!("graph TD\n  A --> B{n}"),
            is_dark: false,
        };
        let mut queue = RenderQueue::default();

        let (start, displaced) = queue.submit(job(1));
        assert_eq!(
            start.map(|j| j.key),
            Some((1, false)),
            "idle queue starts at once"
        );
        assert_eq!(displaced, None);

        // While busy, a newer streaming prefix replaces the older waiting one.
        let (start, displaced) = queue.submit(job(2));
        assert!(start.is_none());
        assert_eq!(displaced, None);
        let (start, displaced) = queue.submit(job(3));
        assert!(start.is_none());
        assert_eq!(displaced, Some((2, false)));

        assert_eq!(queue.finish().map(|j| j.key), Some((3, false)));
        assert!(queue.is_busy(), "stays busy while the next job runs");
        assert!(queue.finish().is_none());
        assert!(!queue.is_busy());

        let (start, _) = queue.submit(job(4));
        assert!(start.is_some(), "idle again after the last job finished");
    }

    #[test]
    fn renders_valid_mermaid_flowchart_in_light_and_dark() {
        let src = "flowchart TD\n  A[User] --> B[ACP v2 Agent]\n  B --> C[Tool Call]";
        assert!(can_parse_mermaid(src));

        let light = render_mermaid_png_result(src, false).expect("light PNG render");
        assert!(light.logical_width > 10.0);
        assert!(light.logical_height > 10.0);
        assert_eq!(&light.png_bytes[..4], b"\x89PNG");

        let dark = render_mermaid_png_result(src, true).expect("dark PNG render");
        assert_eq!(&dark.png_bytes[..4], b"\x89PNG");
    }

    #[test]
    fn incomplete_mermaid_falls_back_cleanly() {
        assert!(!can_parse_mermaid("flowchart TD\n  A[unterminated"));
        assert!(!can_parse_mermaid("not a mermaid diagram at all"));
    }

    #[test]
    fn bounded_lru_evicts_single_oldest_entry_not_entire_cache() {
        let mut cache = BoundedLruCache::new(MAX_CACHE_ENTRIES);
        for i in 0..MAX_CACHE_ENTRIES {
            cache.insert((i as u64, false), i);
        }
        assert_eq!(cache.len(), MAX_CACHE_ENTRIES);

        // Touch entry 0 so entry 1 becomes the least-recently-used entry.
        assert_eq!(cache.get(&(0, false)), Some(&0));

        // Inserting entry #65 evicts only entry 1, preserving the other 63 + new entry.
        cache.insert((MAX_CACHE_ENTRIES as u64, false), MAX_CACHE_ENTRIES);
        assert_eq!(cache.len(), MAX_CACHE_ENTRIES);
        assert!(cache.contains_key(&(0, false)));
        assert!(!cache.contains_key(&(1, false)));
        for i in 2..=MAX_CACHE_ENTRIES {
            assert!(cache.contains_key(&(i as u64, false)));
        }
    }

    #[test]
    fn bounded_lru_updating_existing_key_does_not_evict() {
        let mut cache = BoundedLruCache::new(MAX_CACHE_ENTRIES);
        for i in 0..MAX_CACHE_ENTRIES {
            cache.insert((i as u64, true), i);
        }
        // Updating key 0 in place (e.g. Pending -> Ready) keeps all 64 keys intact.
        cache.insert((0, true), 999);
        assert_eq!(cache.len(), MAX_CACHE_ENTRIES);
        assert_eq!(cache.get(&(0, true)), Some(&999));
        for i in 1..MAX_CACHE_ENTRIES {
            assert!(cache.contains_key(&(i as u64, true)));
        }
    }

    #[test]
    fn lookup_or_mark_pending_deduplicates_concurrent_renders() {
        let cache: Mutex<BoundedLruCache<DiagramCacheKey, DiagramCacheEntry<()>>> =
            Mutex::new(BoundedLruCache::new(MAX_CACHE_ENTRIES));
        let key = (hash_source("flowchart LR\n  A --> B"), false);

        assert!(matches!(
            lookup_or_mark_pending(&cache, key),
            DiagramLookup::ShouldSpawn
        ));
        assert!(matches!(
            lookup_or_mark_pending(&cache, key),
            DiagramLookup::Hit(DiagramCacheEntry::Pending)
        ));

        cache
            .lock()
            .unwrap()
            .insert(key, DiagramCacheEntry::Failed("boom".to_string()));
        assert!(matches!(
            lookup_or_mark_pending(&cache, key),
            DiagramLookup::Hit(DiagramCacheEntry::Failed(ref msg)) if msg == "boom"
        ));
    }

    #[test]
    fn can_parse_mermaid_memoizes_valid_and_incomplete_diagrams() {
        let cache = Mutex::new(BoundedLruCache::new(MAX_PARSE_CACHE_ENTRIES));
        let mut calls = 0usize;

        let valid = "flowchart TD\n  A[Start] --> B[End]";
        let incomplete = "flowchart TD\n  A[unterminated";

        assert!(can_parse_mermaid_cached(&cache, valid, |s| {
            calls += 1;
            parse_mermaid_semantic(s)
        }));
        assert!(can_parse_mermaid_cached(&cache, valid, |s| {
            calls += 1;
            parse_mermaid_semantic(s)
        }));
        assert_eq!(calls, 1, "valid diagram should be parsed only once");

        assert!(!can_parse_mermaid_cached(&cache, incomplete, |s| {
            calls += 1;
            parse_mermaid_semantic(s)
        }));
        assert!(!can_parse_mermaid_cached(&cache, incomplete, |s| {
            calls += 1;
            parse_mermaid_semantic(s)
        }));
        assert_eq!(
            calls, 2,
            "incomplete diagram should be parsed only once per distinct source"
        );

        // Whitespace-only strings fail fast without invoking the parser.
        assert!(!can_parse_mermaid_cached(&cache, "   \n\t ", |_| {
            calls += 1;
            true
        }));
        assert_eq!(calls, 2);
    }
}
