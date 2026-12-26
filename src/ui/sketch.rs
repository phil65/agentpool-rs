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
        geometry::Point,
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
/// Drawings cached per thread (parsed source and theme).
const CACHE_LIMIT: usize = 48;

/// Text of one text element, in scene units relative to the drawing's top-left.
#[derive(Debug, Clone)]
struct SketchText {
    x: f32,
    y: f32,
    width: f32,
    /// Turned about the middle of the text, in radians.
    angle: f32,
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
}

thread_local! {
    static CACHE: RefCell<HashMap<(u64, bool), Rc<Sketch>>> = RefCell::new(HashMap::new());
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
        return Ok(hit);
    }
    let prepared = Rc::new(prepare(&parse(source)?, dark));
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() >= CACHE_LIMIT {
            c.clear();
        }
        c.insert(key, prepared.clone());
    });
    Ok(prepared)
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
    Ok(elements)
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

/// Where an element's points lie in the drawing: turned by its angle about its middle, relative to
/// the drawing's top-left.
#[derive(Clone, Copy)]
struct Placement {
    origin: Point,
    angle: f64,
    middle: Point,
}

impl Placement {
    fn point(self, x: f64, y: f64) -> Point {
        Point::new(x, y).rotate(self.angle, self.middle) - self.origin
    }
}

fn path(ops: &[Op], place: Placement) -> Path {
    let p = |x: f64, y: f64| {
        let point = place.point(x, y);
        [point.x as f32, point.y as f32]
    };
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

/// Paints one drawable as the SVG export does: text, an image's placeholder, freehand ink
/// (filled), a solid fill from the outline, then the rough strokes.
fn paint(
    shape: Shape,
    texts: &mut Vec<SketchText>,
    d: &Drawable,
    place: Placement,
    dark: bool,
) -> Shape {
    let opacity = d.options.opacity;
    if let Some(t) = &d.text {
        let lines: Vec<String> = t.text.split('\n').map(str::to_string).collect();
        let line_h = t.font_size * t.line_height;
        let total_h = line_h * lines.len() as f64;
        let top = match t.vertical_align {
            VerticalAlign::Top => t.y,
            VerticalAlign::Middle => t.y + (t.height - total_h) / 2.0,
            VerticalAlign::Bottom => t.y + t.height - total_h,
        };
        let width = t.width.max(1.0);
        let middle = place.point(t.x + width / 2.0, top + total_h / 2.0);
        texts.push(SketchText {
            x: (middle.x - width / 2.0) as f32,
            y: (middle.y - total_h / 2.0) as f32,
            width: width as f32,
            angle: place.angle as f32,
            lines,
            font_size: t.font_size as f32,
            line_height: line_h as f32,
            align: t.text_align,
            family: t.font_family,
            color: color(t.color, opacity, dark),
        });
        return shape;
    }
    if let Some(img) = &d.image {
        // Embedded images aren't drawn yet: a quiet placeholder of their size.
        let (right, bottom) = (img.x + img.width, img.y + img.height);
        let rect = [
            Op::MoveTo(img.x, img.y),
            Op::LineTo(right, img.y),
            Op::LineTo(right, bottom),
            Op::LineTo(img.x, bottom),
            Op::Close,
        ];
        let rect = path(&rect, place);
        let fill = color(Rgba::new(0.82, 0.82, 0.82, 1.0), opacity, dark);
        let edge = color(Rgba::new(0.53, 0.56, 0.59, 1.0), opacity, dark);
        return shape
            .fill_path(&rect, fill)
            .stroke_path(&rect, 1.0, LineCap::Round, edge);
    }
    let stroke = color(d.options.stroke_color, opacity, dark);
    if let Some(ink) = &d.ink {
        return shape.fill_path_with(&path(ink, place), FillRule::NonZero, stroke);
    }
    let mut shape = shape;
    if d.options.fill_style == FillStyle::Solid
        && let (Some(outline), Some(fill)) = (&d.fill_path, d.options.fill_color)
    {
        shape = shape.fill_path(&path(outline, place), color(fill, opacity, dark));
    }
    let width = d.options.stroke_width.max(0.5) as f32;
    for set in &d.sets {
        shape = shape.stroke_path(&path(set, place), width, LineCap::Round, stroke);
    }
    shape
}

fn prepare(elements: &[Element], dark: bool) -> Sketch {
    let refs: Vec<&Element> = elements.iter().collect();
    let bounds = common_bounds(&refs);
    let (min_x, min_y, w, h) = match bounds {
        Some(b) => (b.min_x, b.min_y, b.width(), b.height()),
        None => (0.0, 0.0, 100.0, 100.0),
    };
    let origin = Point::new(min_x - PADDING, min_y - PADDING);
    let lookup: HashMap<&str, &Element> = refs.iter().map(|e| (e.id(), *e)).collect();
    let mut shape = Shape::new();
    let mut texts = Vec::new();
    for element in &refs {
        let (angle, middle) = element.turn();
        let place = Placement {
            origin,
            angle,
            middle,
        };
        for d in render_element_with_lookup(element, &lookup) {
            shape = paint(shape, &mut texts, &d, place, dark);
        }
    }
    Sketch {
        size: [(w + PADDING * 2.0) as f32, (h + PADDING * 2.0) as f32],
        shape,
        texts,
        elements: elements.len(),
    }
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
    let scale = (max_w / w).min(max_h / h).clamp(0.05, 1.0);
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
            .rotate(t.angle)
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
    move |card, frame| {
        if frame.open
            || !frame
                .language
                .is_some_and(|l| l.eq_ignore_ascii_case("excalidraw"))
        {
            return card;
        }
        match sketch(frame.source, dark) {
            Ok(s) => col()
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
            Err(_) => card,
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
    fn turned_elements_are_drawn_turned() {
        // The box is 200 x 100 at (100, 50), the text in its middle.
        let quarter = SCENE.replace("\"angle\": 0", "\"angle\": 1.5707963267948966");
        let elements = parse(&quarter).unwrap();
        let (angle, middle) = elements[0].turn();
        assert_eq!((middle.x, middle.y), (200.0, 100.0));
        let place = Placement {
            origin: Point::zero(),
            angle,
            middle,
        };
        let outline = [Op::MoveTo(100.0, 50.0), Op::LineTo(300.0, 150.0)];
        let turned = path(&outline, place).bounds().unwrap();
        // x, y, width, height
        assert_eq!(turned.map(f32::round), [150.0, 0.0, 100.0, 200.0]);

        let s = sketch(&quarter, false).unwrap();
        let padding = 2.0 * PADDING as f32;
        assert_eq!(
            s.size.map(f32::round),
            [100.0 + padding, 200.0 + padding],
            "upright now"
        );
        let t = &s.texts[0];
        assert_eq!(t.angle, std::f32::consts::FRAC_PI_2);
        // Its middle stays where it is: 50, 97.5 from the top left of the turned box.
        let middle = (t.x + t.width / 2.0, t.y + t.line_height / 2.0);
        assert_eq!((middle.0.round(), middle.1), (62.0, 109.5));
    }

    #[test]
    fn short_colours_and_transparent_strokes_are_drawn_as_such() {
        use rune::shape::Op::Stroke;
        let strokes = |colour: &str| -> Vec<Color> {
            let source = SCENE.replacen("#1e1e1e", colour, 1);
            let sketch = sketch(&source, false).unwrap();
            let ops = sketch.shape.ops.iter();
            ops.filter_map(|op| match op {
                Stroke { color, .. } => Some(*color),
                _ => None,
            })
            .collect()
        };
        for (colour, rgba) in [
            ("#f00", [1.0, 0.0, 0.0, 1.0]),
            ("#ff000033", [1.0, 0.0, 0.0, 0.2]),
            ("red", [1.0, 0.0, 0.0, 1.0]),
            ("transparent", [0.0; 4]),
        ] {
            let drawn = strokes(colour);
            assert!(!drawn.is_empty());
            for c in drawn {
                assert_eq!([c.r, c.g, c.b, c.a], rgba, "{colour}");
            }
        }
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
        let odd_colour = cases[3].replace("#1e1e1e", "#café!");
        for (i, case) in cases.iter().chain([&odd_colour]).enumerate() {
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
}
