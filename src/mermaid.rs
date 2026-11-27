//! Mermaid diagram Markdown plugin powered by `merman`.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use gpui_kit::{
    App, Image, ImageFormat, IntoElement, ObjectFit, ParentElement as _, Styled as _,
    StyledImage as _, Window,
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
const RENDER_SCALE: f32 = 2.0;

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

static DIAGRAM_CACHE: LazyLock<Mutex<HashMap<(String, bool), Option<CachedDiagram>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Renders fenced ```` ```mermaid ```` code blocks as themed PNG images via `merman`.
///
/// While an agent is streaming an incomplete diagram, `merman` fails semantic
/// parsing and [`MarkdownPlugin::parse`] returns `None`, so `TextView` smoothly
/// falls back to displaying a regular code block until the diagram is valid.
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

    fn render(&self, node: &MarkdownNode, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let source = node
            .data::<MermaidDiagram>()
            .map(|d| d.source.as_str())
            .unwrap_or_default();
        let is_dark = cx.theme().mode.is_dark();

        if let Some(rendered) = get_or_render_diagram(source, is_dark) {
            return div()
                .my_2()
                .p_2()
                .rounded_lg()
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().secondary)
                .overflow_hidden()
                .child(
                    img(rendered.image)
                        .max_w_full()
                        .w(px(rendered.logical_width))
                        .h(px(rendered.logical_height))
                        .object_fit(ObjectFit::ScaleDown),
                );
        }

        // Graceful fallback if rendering fails after parsing succeeded.
        div()
            .my_2()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().muted)
            .text_xs()
            .child(source.to_string())
    }
}

fn can_parse_mermaid(source: &str) -> bool {
    matches!(
        MERMAN_RENDERER.parse_semantic(source, OperationControl::new()),
        Ok(Some(_))
    )
}

fn get_or_render_diagram(source: &str, is_dark: bool) -> Option<CachedDiagram> {
    let key = (source.to_string(), is_dark);

    if let Ok(cache) = DIAGRAM_CACHE.lock()
        && let Some(entry) = cache.get(&key)
    {
        return entry.clone();
    }

    let rendered = render_mermaid_png(source, is_dark);

    if let Ok(mut cache) = DIAGRAM_CACHE.lock() {
        if cache.len() >= MAX_CACHE_ENTRIES {
            cache.clear();
        }
        cache.insert(key, rendered.clone());
    }

    rendered
}

fn render_mermaid_png(source: &str, is_dark: bool) -> Option<CachedDiagram> {
    let control = OperationControl::new();
    let mut raster_options = RasterOptions::default();
    raster_options.scale = RENDER_SCALE;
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
        Ok(_) => return None,
        Err(err) => {
            tracing::warn!("Merman failed to render Mermaid diagram: {err}");
            return None;
        }
    };

    let plan = output.plan();
    let scale = (plan.effective_scale as f32).max(1.0);
    let logical_width = (plan.width_px as f32 / scale).max(1.0);
    let logical_height = (plan.height_px as f32 / scale).max(1.0);
    let image = Arc::new(Image::from_bytes(ImageFormat::Png, output.bytes().to_vec()));

    Some(CachedDiagram {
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
}
