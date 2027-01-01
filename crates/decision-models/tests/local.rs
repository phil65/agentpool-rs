#![cfg(feature = "local")]

use decision_models::*;
use serde_json::json;

#[test]
fn discovery_and_validation_need_no_download_or_runtime() {
    let provider = Local::default();
    let models = provider.models().unwrap().unwrap();
    assert_eq!(models[0].id, "d1-omni-600m");
    assert_eq!(models[1].id, "d1-3b");
    for q in [
        json!({"type":"multi_choice","criteria":{"a":"A","b":"B"}}),
        json!({"type":"box","instructions":"Find the logo"}),
        json!({"type":"extract_number","instructions":"Total"}),
    ] {
        let req = Request::new("x").question("q", serde_json::from_value(q).unwrap());
        assert!(
            matches!(provider.decide(&req),Err(Error::Unsupported{accepted_question_types,..})
            if accepted_question_types==["noul","predicate","choice","score"])
        );
    }
    let remote = json!([{"type":"image_url","image_url":{"url":"https://example.com/image.jpg"}}]);
    for req in [
        Request::default(),
        Request::new("x").question("q", Question::choice("?", [("a", "A")])),
        Request::new("x")
            .question("q", Question::score("?", ["a"; 11]))
            .model("LiquidAI/d1-3B"),
        Request::new("x")
            .question("q", Question::noul("?"))
            .model("unknown"),
        Request::new(remote).question("q", Question::noul("?")),
    ] {
        assert!(matches!(
            provider.decide(&req),
            Err(Error::InvalidRequest(_))
        ));
    }
}

#[test]
#[ignore = "downloads the Omni text model and requires ONNX Runtime"]
fn real_local_decision() {
    let req = Request::new("My card was charged twice. Please refund one charge.")
        .question("refund", Question::noul("The customer wants a refund."));
    let res = Local::default().decide(&req).unwrap();
    assert!(matches!(res.answers["refund"],Answer::Noul{noul,..} if noul>0.5 && noul<=1.0));
}

#[test]
#[ignore = "downloads both text and vision models and requires ONNX Runtime"]
fn real_local_images() {
    use base64::prelude::*;
    let provider = Local::default();
    for color in [[255, 0, 0], [0, 0, 255]] {
        let square = image::RgbImage::from_pixel(64, 64, image::Rgb(color));
        let mut bytes = std::io::Cursor::new(Vec::new());
        square
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        let mut req = Request::new("A picture.")
            .question("red", Question::noul("The image is red."))
            .question(
                "color",
                Question::choice(
                    "What color is the image?",
                    [("blue", "Blue"), ("red", "Red"), ("green", "Green")],
                ),
            )
            .question("light", Question::score("How bright?", ["dim", "bright"]));
        req.assets = Some(
            [(
                "picture".into(),
                Asset {
                    kind: None,
                    format: Format::Png,
                    data_base64: BASE64_STANDARD.encode(bytes.into_inner()),
                },
            )]
            .into(),
        );
        for model in ["d1-omni-600m", "d1-3b"] {
            let res = provider.decide(&req.clone().model(model)).unwrap();
            println!("{}", serde_json::to_string(&res).unwrap());
            // Check that image evidence changes the probability. A separate
            // choice question need not agree with the binary classifier.
            assert!(
                matches!(res.answers["red"], Answer::Noul{noul,..} if (noul>0.5)==(color[0]==255))
            );
            let Answer::Choice {
                choice,
                probabilities: Some(p),
                ..
            } = &res.answers["color"]
            else {
                panic!()
            };
            assert_eq!(p.len(), 3);
            assert!(p.values().all(|v| *v <= p[choice]));
            assert!(
                matches!(res.answers["light"], Answer::Score{score,..} if (0.0..=1.0).contains(&score))
            );
        }
    }
}
