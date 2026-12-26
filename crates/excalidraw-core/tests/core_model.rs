use excalidraw_core::core::{
    bounds::{Bounds, common_bounds, element_bounds},
    collision::{hit_test_element, hit_test_rectangle},
    element::{ArrowElement, Element, ElementBase, ElementType, FixedSegment},
    geometry::Point,
    scene::Scene,
    transform::{rotate_element, translate_element},
    types::FillStyle,
};

fn rect(x: f64, y: f64, w: f64, h: f64) -> Element {
    let mut base = ElementBase::new("test".to_string(), ElementType::Rectangle);
    base.x = x;
    base.y = y;
    base.width = w;
    base.height = h;
    Element::Rectangle { base }
}

#[test]
fn test_element_bounds_basic() {
    let e = rect(10.0, 20.0, 100.0, 50.0);
    let b = element_bounds(&e);
    assert_eq!(b.min_x, 10.0);
    assert_eq!(b.min_y, 20.0);
    assert_eq!(b.max_x, 110.0);
    assert_eq!(b.max_y, 70.0);
    assert_eq!(b.width(), 100.0);
    assert_eq!(b.height(), 50.0);
}

#[test]
fn test_element_bounds_rotated() {
    let mut e = rect(0.0, 0.0, 100.0, 100.0);
    rotate_element(&mut e, std::f64::consts::FRAC_PI_4, Point::new(50.0, 50.0));
    let b = element_bounds(&e);
    assert!(b.width() > 100.0);
    assert!(b.height() > 100.0);
}

#[test]
fn test_hit_test_rectangle_inside() {
    let e = rect(0.0, 0.0, 100.0, 100.0);
    assert!(hit_test_rectangle(&e, Point::new(50.0, 50.0)));
    assert!(!hit_test_rectangle(&e, Point::new(150.0, 50.0)));
}

#[test]
fn test_hit_test_element() {
    let e = rect(0.0, 0.0, 100.0, 100.0);
    assert!(hit_test_element(&e, Point::new(50.0, 50.0), 5.0));
    assert!(!hit_test_element(&e, Point::new(200.0, 200.0), 5.0));
}

#[test]
fn test_translate_element() {
    let mut e = rect(0.0, 0.0, 100.0, 100.0);
    translate_element(&mut e, 10.0, 20.0);
    assert_eq!(e.base().x, 10.0);
    assert_eq!(e.base().y, 20.0);
}

#[test]
fn test_rotate_element() {
    let mut e = rect(0.0, 0.0, 100.0, 100.0);
    rotate_element(&mut e, std::f64::consts::PI / 2.0, Point::new(50.0, 50.0));
    assert!((e.base().angle - std::f64::consts::PI / 2.0).abs() < 1e-6);
}

#[test]
fn test_scene_add_remove() {
    let mut scene = Scene::new();
    assert!(scene.is_empty());
    let e = rect(0.0, 0.0, 10.0, 10.0);
    scene.add(e.clone());
    assert_eq!(scene.len(), 1);
    assert!(scene.get("test").is_some());
    let removed = scene.remove("test");
    assert!(removed.is_some());
    assert!(scene.is_empty());
}

#[test]
fn test_common_bounds() {
    let a = rect(0.0, 0.0, 100.0, 100.0);
    let b = rect(100.0, 100.0, 100.0, 100.0);
    let bounds = common_bounds(&[&a, &b]).unwrap();
    assert_eq!(bounds.min_x, 0.0);
    assert_eq!(bounds.min_y, 0.0);
    assert_eq!(bounds.max_x, 200.0);
    assert_eq!(bounds.max_y, 200.0);
}

#[test]
fn test_bounds_intersects() {
    let a = Bounds::new(0.0, 0.0, 100.0, 100.0);
    let b = Bounds::new(50.0, 50.0, 150.0, 150.0);
    let c = Bounds::new(200.0, 200.0, 300.0, 300.0);
    assert!(a.intersects(&b));
    assert!(!a.intersects(&c));
}

#[test]
fn test_serde_roundtrip() {
    let e = rect(10.0, 20.0, 100.0, 50.0);
    let json = serde_json::to_string(&e).unwrap();
    let back: Element = serde_json::from_str(&json).unwrap();
    assert_eq!(e, back);
}

#[test]
fn test_serde_element_type_tag() {
    let e = rect(0.0, 0.0, 10.0, 10.0);
    let json = serde_json::to_string(&e).unwrap();
    assert!(json.contains("\"type\":\"rectangle\""));
}

#[test]
fn test_serde_roundtrip_newtype_variants() {
    let opts = excalidraw_core::core::factory::ElementOptions::default();
    let cases = vec![
        (
            "text",
            excalidraw_core::core::factory::new_text(0.0, 0.0, "hi", 20.0, &opts),
        ),
        (
            "image",
            excalidraw_core::core::factory::new_image(
                0.0,
                0.0,
                10.0,
                10.0,
                Some("f".to_string()),
                &opts,
            ),
        ),
        (
            "frame",
            excalidraw_core::core::factory::new_frame(0.0, 0.0, 10.0, 10.0, None, &opts),
        ),
        (
            "line",
            excalidraw_core::core::factory::new_line(
                vec![Point::new(0.0, 0.0), Point::new(5.0, 5.0)],
                &opts,
            ),
        ),
        (
            "arrow",
            excalidraw_core::core::factory::new_arrow(
                vec![Point::new(0.0, 0.0), Point::new(5.0, 5.0)],
                None,
                None,
                &opts,
            ),
        ),
        (
            "freedraw",
            excalidraw_core::core::factory::new_freedraw(
                vec![Point::new(0.0, 0.0), Point::new(5.0, 5.0)],
                &opts,
            ),
        ),
        (
            "embeddable",
            excalidraw_core::core::factory::new_embeddable(0.0, 0.0, 10.0, 10.0, &opts),
        ),
        (
            "stickynote",
            excalidraw_core::core::factory::new_sticky_note(0.0, 0.0, 10.0, 10.0, &opts),
        ),
    ];
    for (tag, element) in cases {
        let json = serde_json::to_string(&element).unwrap();
        assert!(
            json.contains(&format!("\"type\":\"{tag}\"")),
            "expected type tag {tag} in {json}"
        );
        assert!(!json.contains("\"kind\""), "kind must not leak into {json}");
        let back: Element = serde_json::from_str(&json).unwrap();
        assert_eq!(element, back, "roundtrip failed for {tag}");
    }
}

/// An element as Excalidraw writes it: points relative to `x` and `y`, the first at 0, 0.
fn from_file(kind: &str, points: &str) -> Element {
    let json = format!(
        r##"{{"id":"a","type":"{kind}","x":300,"y":200,"width":80,"height":40,"angle":0,
        "strokeColor":"#1e1e1e","backgroundColor":"transparent","fillStyle":"solid",
        "strokeWidth":2,"strokeStyle":"solid","roughness":1,"opacity":100,"groupIds":[],
        "frameId":null,"roundness":null,"seed":1,"version":1,"versionNonce":1,"isDeleted":false,
        "boundElements":null,"updated":1,"link":null,"locked":false,"points":{points}}}"##
    );
    serde_json::from_str(&json).unwrap()
}

#[test]
fn points_in_a_file_are_relative_to_the_element() {
    let json = "[[0,0],[-80,10],[-30,40]]";
    for kind in ["line", "arrow", "freedraw"] {
        let element = from_file(kind, json);
        let points = match &element {
            Element::Line(l) => &l.linear.points,
            Element::Arrow(a) => &a.linear.points,
            Element::Freedraw(f) => &f.points,
            other => panic!("{other:?}"),
        };
        let scene = [(300.0, 200.0), (220.0, 210.0), (270.0, 240.0)];
        assert_eq!(*points, scene.map(|(x, y)| Point::new(x, y)), "{kind}");
        let bounds = element_bounds(&element);
        assert_eq!(bounds, Bounds::new(220.0, 200.0, 300.0, 240.0), "{kind}");

        let written = serde_json::to_value(&element).unwrap();
        assert_eq!(
            (&written["x"], &written["y"]),
            (&300.0.into(), &200.0.into())
        );
        assert_eq!(
            written["points"],
            serde_json::json!([[0.0, 0.0], [-80.0, 10.0], [-30.0, 40.0]])
        );
    }
}

#[test]
fn a_turned_line_in_a_file_is_turned_in_the_scene() {
    let mut json = serde_json::to_value(from_file("line", "[[0,0],[80,40]]")).unwrap();
    json["angle"] = std::f64::consts::FRAC_PI_2.into();
    let element: Element = serde_json::from_value(json).unwrap();
    let Element::Line(line) = &element else {
        panic!("a line");
    };
    // About its middle at 340, 220.
    let points: Vec<_> = line
        .linear
        .points
        .iter()
        .map(|p| (p.x.round(), p.y.round()))
        .collect();
    assert_eq!(points, [(360.0, 180.0), (320.0, 260.0)]);
    assert_eq!(element.turn().0, 0.0);
    let bounds = element_bounds(&element);
    assert_eq!(
        (bounds.width().round(), bounds.height().round()),
        (40.0, 80.0)
    );
}

#[test]
fn elbow_segments_move_with_their_arrow() {
    let Element::Arrow(mut arrow) = from_file("arrow", "[[0,0],[80,0],[80,40]]") else {
        panic!("an arrow");
    };
    arrow.fixed_segments = Some(vec![FixedSegment {
        start: Point::new(380.0, 200.0),
        end: Point::new(380.0, 240.0),
        index: 2,
    }]);
    let json = serde_json::to_value(&arrow).unwrap();
    let segment = &json["fixedSegments"][0];
    assert_eq!(segment["start"], serde_json::json!([80.0, 0.0]));
    assert_eq!(segment["end"], serde_json::json!([80.0, 40.0]));
    assert_eq!(serde_json::from_value::<ArrowElement>(json).unwrap(), arrow);
}

#[test]
fn files_of_older_versions_can_be_read() {
    // Without `roundness`, `boundElements`, `updated`, `link`, `locked`, `frameId`, `lineHeight`,
    // `originalText` or `autoResize`.
    let old = |kind: &str, more: &str| {
        let json = format!(
            r##"{{"id":"a","type":"{kind}","x":3,"y":2,"width":80,"height":40,"angle":0,
            "strokeColor":"#000000","backgroundColor":"transparent","fillStyle":"hachure",
            "strokeWidth":1,"strokeStyle":"solid","roughness":1,"opacity":100,"groupIds":[],
            "strokeSharpness":"sharp","seed":1,"version":1,"versionNonce":1,"isDeleted":false,
            "boundElementIds":null{more}}}"##
        );
        serde_json::from_str::<Element>(&json)
    };
    let points = r#","points":[[0,0],[80,40]],"lastCommittedPoint":null"#;
    for (kind, more) in [
        ("rectangle", ""),
        ("line", points),
        ("draw", points),
        ("arrow", points),
    ] {
        let element = old(kind, more).unwrap_or_else(|e| panic!("{kind}: {e}"));
        assert_eq!((element.base().x, element.base().width), (3.0, 80.0));
        assert_eq!(element.base().bound_elements, None);
    }
    let text = r#","text":"Hi","fontSize":28,"fontFamily":1,"textAlign":"center",
        "verticalAlign":"middle","baseline":18"#;
    let Element::Text(text) = old("text", text).unwrap() else {
        panic!("no text");
    };
    assert_eq!((text.text.as_str(), text.font_size), ("Hi", 28.0));
    assert!(text.auto_resize);

    // What Excalidraw takes for all that is missing.
    let bare: Element = serde_json::from_str(r#"{"type":"ellipse","x":5}"#).unwrap();
    let base = bare.base();
    assert_eq!((base.x, base.width, base.opacity), (5.0, 0.0, 100.0));
    assert_eq!(base.stroke_color, "#1e1e1e");
    assert_eq!(base.fill_style, FillStyle::Solid);
}
