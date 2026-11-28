//! Mermaid diagram Markdown plugin powered by `merman`.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, LazyLock, Mutex};

use gpui_kit::{
    App, Div, Image, ImageFormat, InteractiveElement as _, IntoElement, ObjectFit,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, StyledImage as _, Window,
    component::{
        ActiveTheme as _,
        text::{MarkdownNode, MarkdownParseContext, MarkdownPlugin},
    },
    div, img, px,
};
use markdown::mdast;
use merman::{
    OperationControl, PngRequest, RenderOutput, RenderRequest, Renderer, SvgRequest,
    diagram_theme::{DiagramTheme, DiagramThemeCompiler, ThemePreset},
    svg::export::{NativeFontContext, NativeFontOptions, RasterOptions},
};

const NODE_NAME: &str = "mermaid";
const MAX_CACHE_ENTRIES: usize = 64;
const MAX_PARSE_CACHE_ENTRIES: usize = 256;
const RENDER_SCALE: f32 = 2.0;

type DiagramCacheKey = (u64, bool);

#[derive(Debug, Clone, PartialEq, Eq)]
struct MermaidDiagram {
    source: String,
}

#[derive(Clone)]
struct CachedDiagram {
    image: Arc<Image>,
    logical_width: f32,
    logical_height: f32,
}

#[derive(Clone)]
enum DiagramCacheEntry {
    Pending,
    Ready(CachedDiagram),
    Failed(String),
}

enum DiagramLookup {
    Hit(DiagramCacheEntry),
    ShouldSpawn,
}

struct BoundedLruCache<K, V> {
    capacity: usize,
    clock: u64,
    entries: HashMap<K, (V, u64)>,
}

impl<K, V> BoundedLruCache<K, V>
where
    K: Eq + Hash + Clone,
{
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            clock: 0,
            entries: HashMap::with_capacity(capacity),
        }
    }

    fn get(&mut self, key: &K) -> Option<&V> {
        let entry = self.entries.get_mut(key)?;
        self.clock = self.clock.wrapping_add(1);
        entry.1 = self.clock;
        Some(&entry.0)
    }

    fn insert(&mut self, key: K, value: V) {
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

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn contains_key(&self, key: &K) -> bool {
        self.entries.contains_key(key)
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

static DIAGRAM_CACHE: LazyLock<Mutex<BoundedLruCache<DiagramCacheKey, DiagramCacheEntry>>> =
    LazyLock::new(|| Mutex::new(BoundedLruCache::new(MAX_CACHE_ENTRIES)));

static PARSE_CACHE: LazyLock<Mutex<BoundedLruCache<u64, bool>>> =
    LazyLock::new(|| Mutex::new(BoundedLruCache::new(MAX_PARSE_CACHE_ENTRIES)));

/// Renders fenced ```` ```mermaid ```` code blocks as themed PNG images via `merman`.
///
/// While an agent is streaming an incomplete diagram, `merman` fails semantic
/// parsing and [`MarkdownPlugin::parse`] returns `None`, so `TextView` smoothly
/// falls back to displaying a regular code block until the diagram is valid.
/// Once valid, PNG rasterization and system font loading run off the GPUI UI
/// thread and trigger a window repaint when ready.
#[derive(Default, Clone, Copy)]
pub struct MermaidPlugin;

impl MarkdownPlugin for MermaidPlugin {
    fn is_block(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        NODE_NAME
    }

    fn parse(&self, node: &mdast::Node, cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let mdast::Node::Code(code) = node else {
            return None;
        };
        let lang = code.lang.as_deref()?;
        if !lang.eq_ignore_ascii_case("mermaid") {
            return None;
        }
        let source = code.value.trim();
        if source.is_empty() {
            return None;
        }

        // Only claim the block once merman can parse it cleanly; otherwise
        // TextView keeps showing it as a fenced code block (ideal while streaming).
        if !can_parse_mermaid(source) {
            return None;
        }

        let diagram = MermaidDiagram {
            source: source.to_string(),
        };
        Some(
            MarkdownNode::new(NODE_NAME, diagram)
                .text(source)
                .markdown(cx.node_source(node).unwrap_or(source)),
        )
    }

    fn render(&self, node: &MarkdownNode, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let source = node
            .data::<MermaidDiagram>()
            .map(|d| d.source.as_str())
            .unwrap_or_default();
        if source.is_empty() {
            return render_fallback_block(source, None, cx);
        }

        let is_dark = cx.theme().mode.is_dark();
        let key = (hash_source(source), is_dark);

        let entry = match lookup_or_mark_pending(&DIAGRAM_CACHE, key) {
            DiagramLookup::Hit(entry) => entry,
            DiagramLookup::ShouldSpawn => {
                spawn_diagram_render(key, source.to_string(), is_dark, window, cx);
                DiagramCacheEntry::Pending
            }
        };

        match entry {
            DiagramCacheEntry::Ready(rendered) => {
                let img_for_click = rendered.image.clone();
                let diagram_id: gpui_kit::SharedString =
                    format!("mermaid-diagram-{:x}", key.0).into();
                div().my_2().child(
                    div()
                        .id(diagram_id)
                        .p_2()
                        .rounded_lg()
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().secondary)
                        .cursor_pointer()
                        .hover(|s| s.border_color(cx.theme().accent))
                        .overflow_hidden()
                        .on_click(move |_, window, cx| {
                            crate::ui::lightbox::open_image_lightbox(
                                "Mermaid Diagram",
                                img_for_click.clone(),
                                "mermaid-diagram.png",
                                window,
                                cx,
                            );
                        })
                        .child(
                            img(rendered.image)
                                .max_w_full()
                                .w(px(rendered.logical_width))
                                .h(px(rendered.logical_height))
                                .object_fit(ObjectFit::ScaleDown),
                        ),
                )
            }
            DiagramCacheEntry::Pending => render_pending_placeholder(source, cx),
            DiagramCacheEntry::Failed(err) => render_fallback_block(source, Some(&err), cx),
        }
    }
}

fn hash_source(source: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    source.hash(&mut hasher);
    hasher.finish()
}

fn lookup_or_mark_pending(
    cache: &Mutex<BoundedLruCache<DiagramCacheKey, DiagramCacheEntry>>,
    key: DiagramCacheKey,
) -> DiagramLookup {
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

fn spawn_diagram_render(
    key: DiagramCacheKey,
    source: String,
    is_dark: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let bg = cx.background_executor().clone();
    window
        .spawn(cx, async move |async_cx| {
            bg.spawn(async move {
                let entry = match render_mermaid_png_result(&source, is_dark) {
                    Ok(rendered) => DiagramCacheEntry::Ready(rendered),
                    Err(err) => DiagramCacheEntry::Failed(err),
                };
                let mut cache = DIAGRAM_CACHE
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                cache.insert(key, entry);
            })
            .await;

            if async_cx
                .update(|window, cx| {
                    window.refresh();
                    cx.refresh_windows();
                })
                .is_err()
            {
                async_cx.refresh();
            }
        })
        .detach();
}

fn render_pending_placeholder(source: &str, cx: &App) -> Div {
    div()
        .my_2()
        .p_2()
        .rounded_lg()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().secondary)
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div().flex().items_center().gap_2().child(
                div()
                    .px_2()
                    .py(px(2.0))
                    .rounded_sm()
                    .bg(cx.theme().muted)
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("Rendering diagram..."),
            ),
        )
        .child(
            div()
                .p_2()
                .rounded_md()
                .bg(cx.theme().muted)
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(source.to_string()),
        )
}

fn render_fallback_block(source: &str, error: Option<&str>, cx: &App) -> Div {
    let mut container = div()
        .my_2()
        .p_2()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().muted)
        .flex()
        .flex_col()
        .gap_1()
        .text_xs();
    if let Some(err) = error.filter(|e| !e.is_empty()) {
        container = container.child(
            div()
                .text_color(cx.theme().muted_foreground)
                .child(format!("Mermaid render failed: {err}")),
        );
    }
    container.child(source.to_string())
}

fn can_parse_mermaid(source: &str) -> bool {
    can_parse_mermaid_cached(&PARSE_CACHE, source, parse_mermaid_semantic)
}

fn can_parse_mermaid_cached(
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

fn parse_mermaid_semantic(source: &str) -> bool {
    matches!(
        MERMAN_RENDERER.parse_semantic(source, OperationControl::new()),
        Ok(Some(_))
    )
}

#[cfg(test)]
fn render_mermaid_png(source: &str, is_dark: bool) -> Option<CachedDiagram> {
    render_mermaid_png_result(source, is_dark).ok()
}

fn render_mermaid_png_result(source: &str, is_dark: bool) -> Result<CachedDiagram, String> {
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
    let image = Arc::new(Image::from_bytes(ImageFormat::Png, output.bytes().to_vec()));

    Ok(CachedDiagram {
        image,
        logical_width,
        logical_height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_valid_mermaid_flowchart_in_light_and_dark() {
        let src = "flowchart TD\n  A[User] --> B[ACP v2 Agent]\n  B --> C[Tool Call]";
        assert!(can_parse_mermaid(src));

        let light = render_mermaid_png(src, false).expect("light PNG render");
        assert!(light.logical_width > 10.0);
        assert!(light.logical_height > 10.0);
        assert_eq!(&light.image.bytes()[..4], b"\x89PNG");

        let dark = render_mermaid_png(src, true).expect("dark PNG render");
        assert_eq!(&dark.image.bytes()[..4], b"\x89PNG");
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
        let cache = Mutex::new(BoundedLruCache::new(MAX_CACHE_ENTRIES));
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
