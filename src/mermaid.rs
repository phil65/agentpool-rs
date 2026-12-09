//! GPUI Markdown plugin adapter over [`agentpool_core::mermaid`].
//!
//! All headless Mermaid parsing, Merman PNG rasterization, LRU caching, and single-flight
//! scheduling live in `agentpool-core`; this module only wraps the PNG bytes in GPUI's
//! [`Image`] and implements [`MarkdownPlugin`].

use std::sync::{Arc, LazyLock, Mutex};

use agentpool_core::mermaid::{
    BoundedLruCache, DiagramCacheEntry, DiagramCacheKey, DiagramLookup, MAX_CACHE_ENTRIES,
    RenderJob, RenderQueue, can_parse_mermaid, hash_source, lookup_or_mark_pending,
    render_mermaid_png_result,
};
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

const NODE_NAME: &str = "mermaid";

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

static RENDER_QUEUE: LazyLock<Mutex<RenderQueue>> =
    LazyLock::new(|| Mutex::new(RenderQueue::default()));

static DIAGRAM_CACHE: LazyLock<
    Mutex<BoundedLruCache<DiagramCacheKey, DiagramCacheEntry<CachedDiagram>>>,
> = LazyLock::new(|| Mutex::new(BoundedLruCache::new(MAX_CACHE_ENTRIES)));

/// Releases [`RENDER_QUEUE`] if the task driving it is dropped mid-render (its window
/// closed): otherwise the queue would stay busy and no diagram would render again. The
/// running and waiting jobs' `Pending` entries are dropped so they are requested again.
struct RenderQueueGuard {
    running: Option<DiagramCacheKey>,
}

impl Drop for RenderQueueGuard {
    fn drop(&mut self) {
        let Some(running) = self.running.take() else {
            return;
        };
        let waiting = RENDER_QUEUE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .abort();
        let mut cache = DIAGRAM_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for key in std::iter::once(running).chain(waiting) {
            cache.remove_if(&key, |entry| matches!(entry, DiagramCacheEntry::Pending));
        }
    }
}

/// Renders fenced ```` ```mermaid ```` code blocks as themed PNG images via `agentpool-core`.
///
/// While an agent is streaming an incomplete diagram, `can_parse_mermaid` returns `false`
/// and [`MarkdownPlugin::parse`] returns `None`, so `TextView` smoothly falls back to
/// displaying a regular code block until the diagram is valid.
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

fn spawn_diagram_render(
    key: DiagramCacheKey,
    source: String,
    is_dark: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let (start, displaced) = RENDER_QUEUE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .submit(RenderJob {
            key,
            source,
            is_dark,
        });
    if let Some(displaced) = displaced {
        DIAGRAM_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove_if(&displaced, |entry| {
                matches!(entry, DiagramCacheEntry::Pending)
            });
    }
    let Some(mut job) = start else {
        return;
    };

    let bg = cx.background_executor().clone();
    window
        .spawn(cx, async move |async_cx| {
            let mut guard = RenderQueueGuard { running: None };
            loop {
                let RenderJob {
                    key,
                    source,
                    is_dark,
                } = job;
                guard.running = Some(key);
                bg.spawn(async move {
                    let result =
                        std::panic::catch_unwind(|| render_mermaid_png_result(&source, is_dark))
                            .unwrap_or_else(|_| Err("Mermaid renderer panicked".to_string()));
                    let entry = match result {
                        Ok(rendered) => DiagramCacheEntry::Ready(CachedDiagram {
                            image: Arc::new(Image::from_bytes(ImageFormat::Png, rendered.png_bytes)),
                            logical_width: rendered.logical_width,
                            logical_height: rendered.logical_height,
                        }),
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

                let next = RENDER_QUEUE
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .finish();
                match next {
                    Some(next) => job = next,
                    None => {
                        guard.running = None;
                        break;
                    }
                }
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
