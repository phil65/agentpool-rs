//! Excalidraw drawings (`.excalidraw` files and ```` ```excalidraw ```` fences in Markdown, the
//! syntax contexter uses) drawn with Rune: `excalidraw-core` turns each element into hand-drawn
//! paths, which become one [`Shape`] (strokes and fills) plus positioned text.
//!
//! A drawing is parsed and its shape built once per source and theme (a small per-thread
//! cache), so a transcript row that is built again on every streamed token costs a lookup.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use excalidraw_core::{
    core::{
        bounds::common_bounds,
        color::dark_mode_color,
        element::Element,
        scene::SceneData,
        types::{FillStyle, FontFamily, TextAlign, VerticalAlign},
    },
    render::shape::{Drawable, Op, Rgba, render_element_with_lookup},
};
use rune::shape::{FillRule, LineCap, Path, Shape};
use rune::{Color, El, Family, TextStyle, canvas, col, el, text};
use rune_kit::Kit;

/// Space kept around the drawing's elements, in scene units.
const PADDING: f64 = 12.0;
/// Drawings cached per thread (parsed source and theme), and what they may cost together (see
/// [`Sketch::cost`]).
const CACHE_LIMIT: usize = 48;
const MAX_CACHED_COST: usize = 4 * MAX_COST;

/// Text of one text element, in scene units relative to the drawing's top-left.
#[derive(Debug, Clone)]
struct SketchText {
    x: f32,
    y: f32,
    width: f32,
    lines: Vec<String>,
    font_size: f32,
    line_height: f32,
    align: TextAlign,
    family: FontFamily,
    color: Color,
}

/// A drawing ready to show: its strokes and fills as one shape, and its text.
#[derive(Debug, Clone)]
pub struct Sketch {
    /// Size in scene units (Excalidraw's points), padding included.
    pub size: [f32; 2],
    shape: Shape,
    texts: Vec<SketchText>,
    /// Elements drawn.
    pub elements: usize,
    /// How much there is to draw, about the number of points of its outlines.
    cost: usize,
}

type Prepared = Result<Rc<Sketch>, String>;

thread_local! {
    static CACHE: RefCell<HashMap<(u64, bool), Prepared>> = RefCell::new(HashMap::new());
}

/// The drawing in `source` (a whole `.excalidraw` scene, or just its `elements` array),
/// prepared for the dark or light theme.
pub fn sketch(source: &str, dark: bool) -> Result<Rc<Sketch>, String> {
    let key = {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        source.hash(&mut h);
        (h.finish(), dark)
    };
    if let Some(hit) = CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return hit;
    }
    let prepared = parse(source).and_then(|elements| Ok(Rc::new(prepare(&elements, dark)?)));
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        let cost: usize = c
            .values()
            .chain([&prepared])
            .flatten()
            .map(|s| s.cost)
            .sum();
        if c.len() >= CACHE_LIMIT || cost > MAX_CACHED_COST {
            c.clear();
        }
        c.insert(key, prepared.clone());
    });
    prepared
}

fn parse(source: &str) -> Result<Vec<Element>, String> {
    let source = source.trim();
    let elements = if source.starts_with('[') {
        serde_json::from_str::<Vec<Element>>(source).map_err(|e| e.to_string())?
    } else {
        serde_json::from_str::<SceneData>(source)
            .map_err(|e| e.to_string())?
            .elements
    };
    let elements: Vec<Element> = elements.into_iter().filter(|e| !e.is_deleted()).collect();
    if elements.is_empty() {
        return Err("the drawing has no elements".into());
    }
    if let Some(bad) = elements.iter().find(|e| !geometry_in_range(e)) {
        return Err(format!(
            "element \"{}\" has a coordinate or size that is not a number or beyond ±{MAX_COORD}",
            bad.id()
        ));
    }
    if let Some(long) = elements.iter().find(|e| corners(e) > MAX_CORNERS) {
        return Err(format!("element \"{}\" has too many points", long.id()));
    }
    Ok(elements)
}

/// The most points of a line or arrow. More would be too much to draw in any case.
const MAX_CORNERS: usize = 20_000;

fn corners(element: &Element) -> usize {
    match element {
        Element::Line(l) => l.linear.points.len(),
        Element::Arrow(a) => a.linear.points.len(),
        _ => 0,
    }
}

/// The largest coordinate or size drawn. The rough renderer's step counts grow with an element's
/// size (an ellipse's with its perimeter), so a drawing with `width: 1e300` would never finish;
/// real drawings stay far below this.
const MAX_COORD: f64 = 1e6;

fn geometry_in_range(element: &Element) -> bool {
    let ok = |v: f64| v.is_finite() && v.abs() <= MAX_COORD;
    let b = element.base();
    let base_ok = [b.x, b.y, b.width, b.height, b.stroke_width, b.angle]
        .into_iter()
        .all(ok);
    let points_ok = match element {
        Element::Line(l) => l.linear.points.iter().all(|p| ok(p.x) && ok(p.y)),
        Element::Arrow(a) => a.linear.points.iter().all(|p| ok(p.x) && ok(p.y)),
        Element::Freedraw(f) => f.points.iter().all(|p| ok(p.x) && ok(p.y)),
        Element::Text(t) => ok(t.font_size) && ok(t.line_height),
        _ => true,
    };
    base_ok && points_ok
}

fn color(c: Rgba, opacity: f64, dark: bool) -> Color {
    let channel = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    let (r, g, b) = (channel(c.r), channel(c.g), channel(c.b));
    // Excalidraw's dark mode inverts the drawing's colours (`invert(93%) hue-rotate(180deg)`).
    let (r, g, b) = if dark {
        dark_mode_color(r, g, b)
    } else {
        (r, g, b)
    };
    let a = (c.a * (opacity / 100.0).clamp(0.0, 1.0)) as f32;
    Color {
        r: f32::from(r) / 255.0,
        g: f32::from(g) / 255.0,
        b: f32::from(b) / 255.0,
        a,
    }
}

fn path(ops: &[Op], dx: f64, dy: f64) -> Path {
    let p = |x: f64, y: f64| [(x - dx) as f32, (y - dy) as f32];
    let mut path = Path::new();
    for op in ops {
        path = match *op {
            Op::MoveTo(x, y) => path.move_to(p(x, y)),
            Op::LineTo(x, y) => path.line_to(p(x, y)),
            Op::QuadraticTo(cx, cy, x, y) => path.quad_to(p(cx, cy), p(x, y)),
            Op::CubicTo(c1x, c1y, c2x, c2y, x, y) => {
                path.cubic_to(p(c1x, c1y), p(c2x, c2y), p(x, y))
            }
            Op::Close => path.close(),
        };
    }
    path
}

/// What one drawing may cost, and all drawings of one message together (see [`Sketch::cost`]). A
/// drawing of a thousand elements costs about 300,000.
const MAX_COST: usize = 1_000_000;
/// The cost of a line of text, and of a point of a translucent stroke.
const LINE_COST: usize = 100;
const TRANSLUCENT_COST: usize = 3;

/// The largest font drawn, in scene units.
const MAX_FONT_SIZE: f64 = 2_000.0;
/// The largest line height drawn, in font sizes.
const MAX_LINE_HEIGHT: f64 = 10.0;

fn point_count(path: &Path) -> usize {
    path.subpaths.iter().map(|sub| sub.points.len()).sum()
}

/// Whether an outline has so many points or crosses itself so often that filling it, or stroking it
/// translucently, would take too long: Rune cuts it into areas that do not cross for both, which
/// takes the square of the crossings.
fn is_tangled(path: &Path) -> bool {
    const MAX_POINTS: usize = 20_000;
    const MAX_CROSSINGS: usize = 1_000;
    const MAX_COMPARED: usize = 4_000_000;
    if point_count(path) > MAX_POINTS {
        return true;
    }
    type Point = [f32; 2];
    let mut edges: Vec<(Point, Point)> = Vec::new();
    for sub in &path.subpaths {
        let ends = sub.points.iter().skip(1).chain(sub.points.first());
        edges.extend(sub.points.iter().copied().zip(ends.copied()));
    }
    edges.retain(|(a, b)| a != b);
    edges.sort_unstable_by(|a, b| a.0[0].min(a.1[0]).total_cmp(&b.0[0].min(b.1[0])));
    let side = |(a, b): (Point, Point), p: Point| {
        (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
    };
    let apart = |a: (Point, Point), b: (Point, Point)| {
        a.0[1].max(a.1[1]) < b.0[1].min(b.1[1]) || b.0[1].max(b.1[1]) < a.0[1].min(a.1[1])
    };
    let (mut compared, mut crossings) = (0, 0);
    for (i, &a) in edges.iter().enumerate() {
        let right = a.0[0].max(a.1[0]);
        let near = edges[i + 1..]
            .iter()
            .take_while(|b| b.0[0].min(b.1[0]) <= right);
        for &b in near {
            compared += 1;
            let joined = a.0 == b.0 || a.0 == b.1 || a.1 == b.0 || a.1 == b.1;
            if !joined
                && !apart(a, b)
                && side(a, b.0) * side(a, b.1) <= 0.0
                && side(b, a.0) * side(b, a.1) <= 0.0
            {
                crossings += 1;
            }
            if crossings > MAX_CROSSINGS || compared > MAX_COMPARED {
                return true;
            }
        }
    }
    false
}

/// Strokes `path`. A translucent one that crosses itself too often is drawn edge by edge, so that
/// it is darker where it crosses itself.
fn stroke(shape: Shape, path: &Path, width: f32, color: Color) -> Shape {
    if color.a >= 1.0 || !is_tangled(path) {
        return shape.stroke_path(path, width, LineCap::Round, color);
    }
    let edges = path.subpaths.iter().flat_map(|sub| sub.points.windows(2));
    edges.fold(shape, |shape, edge| {
        shape.stroke(edge.to_vec(), width, color)
    })
}

/// Paints one drawable as the SVG export does: text, an image's placeholder, freehand ink
/// (filled), a solid fill from the outline, then the rough strokes.
fn paint(
    shape: Shape,
    texts: &mut Vec<SketchText>,
    d: &Drawable,
    o: [f64; 2],
    dark: bool,
) -> Shape {
    let [dx, dy] = o;
    let opacity = d.options.opacity;
    if let Some(t) = &d.text {
        let lines: Vec<String> = t.text.split('\n').map(str::to_string).collect();
        let font_size = t.font_size.clamp(0.0, MAX_FONT_SIZE);
        let line_h = font_size * t.line_height.clamp(0.0, MAX_LINE_HEIGHT);
        let total_h = line_h * lines.len() as f64;
        let top = match t.vertical_align {
            VerticalAlign::Top => t.y,
            VerticalAlign::Middle => t.y + (t.height - total_h) / 2.0,
            VerticalAlign::Bottom => t.y + t.height - total_h,
        };
        texts.push(SketchText {
            x: (t.x - dx) as f32,
            y: (top - dy) as f32,
            width: t.width.max(1.0) as f32,
            lines,
            font_size: font_size as f32,
            line_height: line_h as f32,
            align: t.text_align,
            family: t.font_family,
            color: color(t.color, opacity, dark),
        });
        return shape;
    }
    if let Some(img) = &d.image {
        // Embedded images aren't drawn yet: a quiet placeholder of their size.
        let rect = Path::new()
            .move_to([(img.x - dx) as f32, (img.y - dy) as f32])
            .line_to([(img.x + img.width - dx) as f32, (img.y - dy) as f32])
            .line_to([
                (img.x + img.width - dx) as f32,
                (img.y + img.height - dy) as f32,
            ])
            .line_to([(img.x - dx) as f32, (img.y + img.height - dy) as f32])
            .close();
        let fill = color(Rgba::new(0.82, 0.82, 0.82, 1.0), opacity, dark);
        let edge = color(Rgba::new(0.53, 0.56, 0.59, 1.0), opacity, dark);
        return shape
            .fill_path(&rect, fill)
            .stroke_path(&rect, 1.0, LineCap::Round, edge);
    }
    let ink_color = color(d.options.stroke_color, opacity, dark);
    if let Some(ink) = &d.ink {
        let ink = path(ink, dx, dy);
        if is_tangled(&ink) {
            // The edges of the ink, wide enough to meet in its middle.
            let width = (d.options.stroke_width * 2.0).max(0.5) as f32;
            return stroke(shape, &ink, width, ink_color);
        }
        return shape.fill_path_with(&ink, FillRule::NonZero, ink_color);
    }
    let mut shape = shape;
    if d.options.fill_style == FillStyle::Solid
        && let (Some(outline), Some(fill)) = (&d.fill_path, d.options.fill_color)
    {
        let outline = path(outline, dx, dy);
        if !is_tangled(&outline) {
            shape = shape.fill_path(&outline, color(fill, opacity, dark));
        }
    }
    let width = d.options.stroke_width.max(0.5) as f32;
    for set in &d.sets {
        shape = stroke(shape, &path(set, dx, dy), width, ink_color);
    }
    shape
}

/// The cost of drawing `ops` (see [`Sketch::cost`]).
fn cost(ops: &[rune::shape::Op]) -> usize {
    use rune::shape::Op;
    let op_cost = |op: &Op| match op {
        Op::Stroke { points, color, .. } if color.a < 1.0 => points.len() * TRANSLUCENT_COST,
        Op::Stroke { points, .. } | Op::Fill { points, .. } => points.len(),
        Op::FillCompound { contours, .. } => contours.iter().map(Vec::len).sum(),
        _ => 1,
    };
    ops.iter().map(op_cost).sum()
}

fn prepare(elements: &[Element], dark: bool) -> Result<Sketch, String> {
    let refs: Vec<&Element> = elements.iter().collect();
    let bounds = common_bounds(&refs);
    let (min_x, min_y, w, h) = match bounds {
        Some(b) => (b.min_x, b.min_y, b.width(), b.height()),
        None => (0.0, 0.0, 100.0, 100.0),
    };
    let origin = [min_x - PADDING, min_y - PADDING];
    let lookup: HashMap<&str, &Element> = refs.iter().map(|e| (e.id(), *e)).collect();
    let mut shape = Shape::new();
    let mut texts: Vec<SketchText> = Vec::new();
    let mut total = 0;
    for element in &refs {
        let (ops, blocks) = (shape.ops.len(), texts.len());
        for d in render_element_with_lookup(element, &lookup) {
            shape = paint(shape, &mut texts, &d, origin, dark);
        }
        let lines: usize = texts[blocks..].iter().map(|t| t.lines.len()).sum();
        total += cost(&shape.ops[ops..]) + lines * LINE_COST;
        if total > MAX_COST {
            return Err("the drawing is too large to be shown".into());
        }
    }
    Ok(Sketch {
        size: [(w + PADDING * 2.0) as f32, (h + PADDING * 2.0) as f32],
        shape,
        texts,
        elements: elements.len(),
        cost: total,
    })
}

/// The font a text element is drawn in: Virgil for the hand-drawn families (Excalifont isn't
/// bundled, see `excalidraw_core::fonts`), the app's sans or mono for the others.
fn family(f: FontFamily) -> Family {
    match f {
        FontFamily::Helvetica
        | FontFamily::Assistant
        | FontFamily::Liberation
        | FontFamily::Nunito
        | FontFamily::Lilita => Family::Sans,
        FontFamily::Cascadia => Family::Mono,
        FontFamily::Virgil
        | FontFamily::Excalifont
        | FontFamily::ComicShanns
        | FontFamily::Xiaolai => Family::Named(excalidraw_core::fonts::VIRGIL_FAMILY),
    }
}

/// `sketch` drawn at most `max_w` × `max_h` points (scaled down to fit, never up), keyed `key`.
pub fn sketch_view(key: &str, sketch: &Sketch, max_w: f32, max_h: f32) -> El {
    let [w, h] = sketch.size;
    let scale = (max_w / w).min(max_h / h).clamp(1e-4, 1.0);
    let mut content = el()
        .absolute(0.0, 0.0)
        .size(w, h)
        .origin(0.0, 0.0)
        .scale(scale)
        .child(canvas(sketch.shape.clone()).absolute(0.0, 0.0).size(w, h));
    for (i, t) in sketch.texts.iter().enumerate() {
        let style = TextStyle {
            family: family(t.family),
            ..TextStyle::new(t.font_size, 400.0).lh(t.line_height)
        };
        let mut block = col()
            .key(format!("{key}-t{i}"))
            .absolute(t.x, t.y)
            .w(t.width);
        block = match t.align {
            TextAlign::Left => block.items_start(),
            TextAlign::Center => block.items_center(),
            TextAlign::Right => block.items_end(),
        };
        for line in &t.lines {
            block = block.child(text(line.clone()).font(style).color(t.color));
        }
        content = content.child(block);
    }
    el().key(key.to_string())
        .size(w * scale, h * scale)
        .clip_soft(0.0)
        .role("figure")
        .label(format!("Drawing with {} elements", sketch.elements))
        .child(content)
}

/// A ```` ```excalidraw ```` fence in Markdown as its drawing, fitted to `text_width` (the
/// column the Markdown fills; 0 while unknown): for [`rune_kit::Markdown::code_frame`]. Other
/// fences, and drawings still arriving or that don't parse, keep their code card.
pub fn code_frame(
    k: &Kit,
    text_width: f32,
) -> impl Fn(El, &rune_kit::CodeFrame<'_>) -> El + 'static {
    let dark = k.dark;
    // Inside the card's padding and border.
    let max_w = if text_width > 0.0 {
        (text_width - 18.0).max(80.0)
    } else {
        760.0
    };
    let border = k.c.border_muted;
    let radius = k.radius.md;
    // All drawings of a message are laid out at once.
    let drawn = std::cell::Cell::new(0);
    move |card, frame| {
        if frame.open
            || !frame
                .language
                .is_some_and(|l| l.eq_ignore_ascii_case("excalidraw"))
        {
            return card;
        }
        let fits = |s: &Rc<Sketch>| {
            let total = drawn.get() + s.cost;
            let fits = total <= MAX_COST;
            if fits {
                drawn.set(total);
            }
            fits
        };
        match sketch(frame.source, dark) {
            Ok(s) if fits(&s) => col()
                .key(format!("sketch-{}", frame.index))
                .w_full()
                .items_center()
                .padding(8.0)
                .radius(radius)
                .border(1.0, border)
                .child(sketch_view(
                    &format!("sketch-{}-view", frame.index),
                    &s,
                    max_w,
                    520.0,
                )),
            _ => card,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCENE: &str = r##"{
      "type": "excalidraw", "version": 2, "source": "test",
      "elements": [
        {"id": "box", "type": "rectangle", "x": 100, "y": 50, "width": 200, "height": 100,
         "angle": 0, "strokeColor": "#1e1e1e", "backgroundColor": "#a5d8ff", "fillStyle": "hachure",
         "strokeWidth": 2, "strokeStyle": "solid", "roughness": 1, "opacity": 100,
         "groupIds": [], "frameId": null, "roundness": null, "seed": 7, "version": 1,
         "versionNonce": 1, "isDeleted": false, "boundElements": null, "updated": 1,
         "link": null, "locked": false},
        {"id": "label", "type": "text", "x": 120, "y": 85, "width": 160, "height": 25,
         "angle": 0, "strokeColor": "#1e1e1e", "backgroundColor": "transparent",
         "fillStyle": "solid", "strokeWidth": 1, "strokeStyle": "solid", "roughness": 1,
         "opacity": 100, "groupIds": [], "frameId": null, "roundness": null, "seed": 8,
         "version": 1, "versionNonce": 1, "isDeleted": false, "boundElements": null,
         "updated": 1, "link": null, "locked": false, "text": "Hello sketch", "fontSize": 20,
         "fontFamily": 1, "textAlign": "center", "verticalAlign": "middle",
         "containerId": null, "originalText": "Hello sketch", "lineHeight": 1.25,
         "autoResize": true}
      ],
      "appState": {"viewBackgroundColor": "#ffffff"}, "files": {}
    }"##;

    #[test]
    fn a_scene_becomes_strokes_and_text() {
        let s = sketch(SCENE, false).expect("parses");
        assert_eq!(s.elements, 2);
        assert_eq!(s.texts.len(), 1);
        assert_eq!(s.texts[0].lines, vec!["Hello sketch".to_string()]);
        // The drawing starts at its elements' top-left, padding included.
        assert!(
            (s.size[0] - (200.0 + 2.0 * PADDING as f32)).abs() < 2.0,
            "{:?}",
            s.size
        );
        assert!(!s.shape.is_empty());
    }

    #[test]
    fn a_bare_elements_array_works_and_junk_does_not() {
        let elements = SCENE
            .split_once("\"elements\":")
            .and_then(|(_, rest)| rest.split_once(",\n      \"appState\""))
            .map(|(arr, _)| arr.trim())
            .unwrap();
        assert!(sketch(elements, true).is_ok());
        assert!(sketch("{\"type\": \"excalidraw\", \"elements\": []}", false).is_err());
        assert!(sketch("not json", false).is_err());
    }

    #[test]
    fn dark_mode_inverts_colours_like_excalidraw() {
        let ink = color(Rgba::new(0.118, 0.118, 0.118, 1.0), 100.0, true);
        assert!(ink.r > 0.8, "near-black ink turns light: {ink:?}");
        let half = color(Rgba::new(0.0, 0.0, 0.0, 1.0), 50.0, false);
        assert!((half.a - 0.5).abs() < 0.01);
    }
}

#[cfg(test)]
mod ui_tests {
    use agentpool_core::services::agent::AgentEvent;
    use rune::{Env, Runtime};

    use crate::{demo, state::AppState, ui};

    fn runtime(scene: fn(&mut AppState)) -> Runtime<AppState> {
        let mut s = AppState::init();
        scene(&mut s);
        let env = Env {
            system_dark: true,
            scale: 1.0,
        };
        let mut rt = Runtime::new(s, ui::view, (1320.0, 860.0), env);
        for _ in 0..40 {
            rt.frame(1.0 / 30.0);
        }
        rt
    }

    #[test]
    fn excalidraw_fences_and_files_are_drawn_within_their_column() {
        let rt = runtime(demo::scene_sketch);
        // (Markdown keys the card itself as its block; the drawing keeps its key.)
        let ([_, _, w, h], _) = rt.presented("sketch-0-view").expect("the fence is drawn");
        assert!(h > 100.0, "drawn at a readable size: {w}x{h}");
        let column = rt.state.transcript_text_width;
        assert!(
            column > 0.0 && w <= column,
            "fits the column: {w} of {column}"
        );
        assert!(
            rt.presented("viewer-sketch").is_some(),
            "the viewer draws the file"
        );
    }

    #[test]
    fn a_fence_that_is_no_drawing_keeps_its_code_card() {
        let mut rt = runtime(demo::scene_full);
        let sid = rt
            .state
            .active_session()
            .thread
            .session_id()
            .unwrap()
            .to_string();
        rt.update(move |s, _| {
            s.handle_agent_events_for(
                1,
                vec![AgentEvent::SessionEvent {
                    session_id: sid,
                    event: Box::new(AgentEvent::AgentMessageChunk {
                        message_id: "m-broken".into(),
                        text: "```excalidraw\n{\"elements\": \"nope\"}\n```".into(),
                    }),
                }],
            );
        });
        for _ in 0..20 {
            rt.frame(1.0 / 30.0);
        }
        assert!(rt.presented("sketch-0-view").is_none());
    }
}

#[cfg(test)]
mod robustness_tests {
    use serde_json::json;

    /// Malformed or hostile drawings (an agent writes them into the transcript) neither panic nor
    /// hang the renderer: each one draws or comes back as an error.
    #[test]
    fn malformed_drawings_are_drawn_or_refused() {
        let base = r##""angle":0,"strokeColor":"#1e1e1e","backgroundColor":"transparent","fillStyle":"solid","strokeWidth":2,"strokeStyle":"solid","roughness":1,"opacity":100,"groupIds":[],"frameId":null,"roundness":null,"seed":1,"version":1,"versionNonce":1,"isDeleted":false,"boundElements":null,"updated":1,"link":null,"locked":false"##;
        let cases = [
            format!(
                r##"[{{"id":"a","type":"line","x":0,"y":0,"width":0,"height":0,"points":[],{base}}}]"##
            ),
            format!(
                r##"[{{"id":"a","type":"arrow","x":0,"y":0,"width":0,"height":0,"points":[[0,0]],{base}}}]"##
            ),
            format!(
                r##"[{{"id":"a","type":"freedraw","x":0,"y":0,"width":0,"height":0,"points":[],"pressures":[],"simulatePressure":true,{base}}}]"##
            ),
            format!(
                r##"[{{"id":"a","type":"rectangle","x":0,"y":0,"width":0,"height":0,{base}}}]"##
            ),
            format!(
                r##"[{{"id":"a","type":"ellipse","x":1e300,"y":-1e300,"width":1e300,"height":1e300,{base}}}]"##
            ),
            format!(
                r##"[{{"id":"a","type":"text","x":0,"y":0,"width":0,"height":0,"text":"","fontSize":0,"fontFamily":99,"textAlign":"left","verticalAlign":"top","containerId":"missing","originalText":"","lineHeight":0,{base}}}]"##
            ),
            format!(
                r##"[{{"id":"a","type":"arrow","x":0,"y":0,"width":10,"height":10,"points":[[0,0],[10,10]],"startBinding":{{"elementId":"nope","focus":0,"gap":0}},"endBinding":null,{base}}}]"##
            ),
        ];
        for (i, case) in cases.iter().enumerate() {
            let result = std::panic::catch_unwind(|| super::sketch(case, false).map(|s| s.size));
            assert!(result.is_ok(), "case {i} panicked");
        }
        // The huge ellipse is refused before rendering, naming the element.
        let huge = super::sketch(&cases[4], false).expect_err("out-of-range ellipse refused");
        assert!(huge.contains("\"a\""), "{huge}");
    }

    #[test]
    fn non_finite_points_are_refused() {
        let line = r##"[{"id":"l","type":"line","x":0,"y":0,"width":10,"height":10,"angle":0,"strokeColor":"#1e1e1e","backgroundColor":"transparent","fillStyle":"solid","strokeWidth":2,"strokeStyle":"solid","roughness":1,"opacity":100,"groupIds":[],"frameId":null,"roundness":null,"seed":1,"version":1,"versionNonce":1,"isDeleted":false,"boundElements":null,"updated":1,"link":null,"locked":false,"points":[[0,0],[5e9,1]]}]"##;
        assert!(super::sketch(line, false).is_err());
    }

    fn element(kind: &str, more: serde_json::Value) -> serde_json::Value {
        let mut element = serde_json::json!({
            "id": "a", "type": kind, "x": 0, "y": 0, "width": 200, "height": 200, "angle": 0,
            "strokeColor": "#1e1e1e", "backgroundColor": "#a5d8ff", "fillStyle": "solid",
            "strokeWidth": 2, "strokeStyle": "solid", "roughness": 1, "opacity": 100,
            "groupIds": [], "frameId": null, "roundness": null, "seed": 1, "version": 1,
            "versionNonce": 1, "isDeleted": false, "boundElements": null, "updated": 1,
            "link": null, "locked": false, "fontSize": 20, "fontFamily": 1, "textAlign": "left",
            "verticalAlign": "top", "containerId": null, "originalText": "", "lineHeight": 1.25,
            "autoResize": true, "fileId": null, "name": "Frame"
        });
        for (key, value) in more.as_object().unwrap() {
            element[key] = value.clone();
        }
        element
    }

    fn cost(elements: &[serde_json::Value]) -> Result<usize, String> {
        let source = serde_json::to_string(elements).unwrap();
        super::sketch(&source, false).map(|s| s.cost)
    }

    /// Lines all over a square of 1000 units, which cross each other.
    fn scribble(n: u64) -> Vec<[u64; 2]> {
        (1..=n)
            .map(|i| [i * 7919 % 1009, i * i * 104_729 % 1013])
            .collect()
    }

    #[test]
    fn a_small_source_is_never_much_to_draw() {
        let kinds = [
            "rectangle",
            "diamond",
            "ellipse",
            "frame",
            "iframe",
            "embeddable",
        ];
        for kind in kinds {
            for (fill, stroke) in [
                ("hachure", "solid"),
                ("cross-hatch", "dashed"),
                ("zigzag", "dotted"),
            ] {
                for more in [
                    json!({"roughness": -3}),
                    json!({"roughness": -7.0 / 3.0}),
                    json!({"roughness": 1e16}),
                    json!({"roughness": 1e300}),
                    json!({"width": 1e6, "height": 1e6}),
                    json!({"width": 1e6, "roughness": 0}),
                    json!({"height": 1e6, "roughness": 0}),
                    json!({"roundness": {"type": 3, "value": -1e300}}),
                    json!({"seed": i64::MAX}),
                    json!({"strokeWidth": 1e6, "opacity": 50}),
                ] {
                    let mut element = element(kind, more);
                    element["fillStyle"] = fill.into();
                    element["strokeStyle"] = stroke.into();
                    let cost = cost(std::slice::from_ref(&element)).unwrap();
                    assert!(cost < super::MAX_COST / 10, "{cost} for {element}");
                }
            }
        }
    }

    #[test]
    fn drawings_that_are_too_large_are_refused() {
        let large = json!({"width": 1e6, "height": 1e6, "strokeStyle": "dotted"});
        let shape = element("ellipse", large);
        assert!(cost(&vec![shape.clone(); 10]).is_ok());
        assert!(cost(&vec![shape; 1000]).is_err());
        let text = |text: &str| cost(&[element("text", json!({ "text": text }))]);
        assert!(text(&"line\n".repeat(500)).is_ok());
        assert!(text(&"\n".repeat(100_000)).is_err());
        let narrow = json!({"text": "a".repeat(100_000), "containerId": "box", "width": 1});
        assert!(cost(&[element("text", narrow)]).is_err());
        let line = |n| cost(&[element("line", json!({ "points": scribble(n) }))]);
        assert!(line(1000).is_ok());
        assert!(line(60_000).is_err());
    }

    #[test]
    fn a_scribble_is_not_cut_into_areas() {
        use rune::shape::Op::{Fill, FillCompound, Stroke};
        let ops = |kind: &str, points: &[[u64; 2]], opacity: u32| {
            let more = json!({"points": points, "polygon": true, "opacity": opacity,
                "roundness": {"type": 2}});
            let source = json!([element(kind, more)]).to_string();
            super::sketch(&source, false).unwrap().shape.ops.clone()
        };
        let filled = |ops: &[rune::shape::Op]| {
            let mut ops = ops.iter();
            ops.any(|op| matches!(op, Fill { .. } | FillCompound { .. }))
        };
        let few = scribble(8);
        assert!(filled(&ops("freedraw", &few, 100)));
        assert!(filled(&ops("line", &few, 100)));
        for kind in ["freedraw", "line"] {
            assert!(!filled(&ops(kind, &scribble(800), 100)), "{kind}");
            for op in ops(kind, &scribble(800), 50) {
                assert!(matches!(op, Stroke { points, .. } if points.len() == 2));
            }
        }
    }

    #[test]
    fn huge_text_is_limited() {
        let more = json!({"text": "Hi", "fontSize": 1e6, "lineHeight": 1e6});
        let source = json!([element("text", more)]).to_string();
        let sketch = super::sketch(&source, false).unwrap();
        let text = &sketch.texts[0];
        assert_eq!((text.font_size, text.line_height), (2_000.0, 20_000.0));
    }

    #[test]
    fn all_drawings_of_a_message_have_one_limit() {
        use agentpool_core::services::agent::AgentEvent;

        let source = |x: u64| {
            let more = json!({"points": scribble(5000), "x": x});
            json!([element("line", more)]).to_string()
        };
        let cost = super::sketch(&source(0), false).unwrap().cost;
        let fit = super::MAX_COST / cost;
        assert!((1..10).contains(&fit), "{cost}");
        let fences = (0..=fit).map(|i| format!("```excalidraw\n{}\n```\n", source(i as u64)));
        let env = rune::Env {
            system_dark: true,
            scale: 1.0,
        };
        let state = crate::state::AppState::init();
        let mut rt = rune::Runtime::new(state, crate::ui::view, (1320.0, 9000.0), env);
        let text: String = fences.collect();
        rt.update(|s, _| {
            let message = AgentEvent::AgentMessageChunk {
                message_id: "m".into(),
                text,
            };
            s.handle_agent_events_for(1, vec![message]);
        });
        for _ in 0..5 {
            rt.frame(1.0 / 30.0);
        }
        let drawn = (0..=fit).filter(|i| rt.presented(&format!("sketch-{i}-view")).is_some());
        assert_eq!(drawn.count(), fit);
    }
}
