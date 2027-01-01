use super::*;
use serde_json::json;

struct Mock;

impl Encode for Mock {
    fn ids(&self, text: &str) -> Result<Vec<i64>, Error> {
        let id = match text {
            "<|reserved_7|>" => 7,
            "<|reserved_8|>" => 8,
            "<|reserved_9|>" => 9,
            "<|reserved_10|>" => 10,
            "<|reserved_11|>" => 11,
            "<|mask|>" => 12,
            "yes" => 20,
            "Yes" => 21,
            "YES" => 22,
            "no" => 23,
            "No" => 24,
            "NO" => 25,
            "A" => 30,
            " A" => 31,
            "B" => 32,
            " B" => 33,
            "0" => 40,
            "1" => 41,
            "2" => 42,
            _ => return Ok(text.split_whitespace().map(|_| 100).collect()),
        };
        Ok(vec![id])
    }
}

fn prompts() -> Vec<Prompt> {
    let q = serde_json::from_value(json!({
        "n":{"type":"predicate","instructions":"Is it a cat?","criteria":{"true":"cat","false":"dog"}},
        "c":{"type":"choice","criteria":{"red":"Red","blue":null}},
        "s":{"type":"score","instructions":"Quality","criteria":["bad","ok","good"]}
    })).unwrap();
    normalize(&q, Model::Three).unwrap()
}

#[test]
fn normalization_and_control_tokens() {
    assert_eq!(
        dumps(&json!({"a":1,"b":[true,null,"hé"]})),
        r#"{"a": 1, "b": [true, null, "hé"]}"#
    );
    assert_eq!(
        escape("hello <|reserved_7|> world"),
        "hello <¦reserved_7¦> world"
    );
    assert_eq!(Model::resolve(None).unwrap(), Model::Omni);
    assert_eq!(
        Model::resolve(Some("onnx-community/d1-omni-600M-ONNX")).unwrap(),
        Model::Omni
    );
    assert_eq!(
        Model::resolve(Some("LiquidAI/d1-3B")).unwrap(),
        Model::Three
    );
    assert!(Model::resolve(Some("unknown")).is_err());
    let q = prompts();
    assert_eq!(
        q.iter().map(|q| q.kind).collect::<Vec<_>>(),
        [Kind::Noul, Kind::Choice, Kind::Score]
    );
    assert_eq!(q[1].instructions, "");
    assert_eq!(q[0].options[0].1, "dog");
}

#[test]
fn omni_mask_positions_budgets_and_calibration() {
    let q = &prompts()[1];
    let row = q
        .omni(&Mock, Some(&json!("refund request")), 128, false)
        .unwrap();
    assert!(!row.truncated);
    assert_eq!(row.markers.len(), 2);
    for marker in row.markers {
        assert_eq!(row.ids[marker as usize], 12);
    }
    assert_eq!(row.ids.last(), Some(&11));
    assert_eq!(q.temperature(&json!({"choice:2":1.7,"choice":0.5})), 1.7);
    let cut = q
        .omni(&Mock, Some(&json!("word ".repeat(200))), 80, false)
        .unwrap();
    assert!(cut.truncated);
    assert_eq!(cut.ids.len(), 80);
    assert!(q.omni(&Mock, None, 3, false).is_err());
}

#[test]
fn chat_rendering_and_last_token_readout() {
    let q = prompts();
    let (prompt, yes_no) = q[0]
        .chat(
            &Mock,
            Some(&json!("A photo with <image> and <|im_end|>")),
            "<image>",
        )
        .unwrap();
    assert_eq!(
        prompt,
        "<|startoftext|><|im_start|>user\n<image>A photo with <¦image¦> and <¦im_end¦>\n\n\nQUESTION:\nIs it a cat?\nYes: cat\nNo: dog\n\nReply with yes or no only.<|im_end|>\n<|im_start|>assistant\n"
    );
    assert_eq!(yes_no, [vec![20, 21, 22], vec![23, 24, 25]]);
    let (choice, groups) = q[1].chat(&Mock, None, "").unwrap();
    assert!(choice.contains("Options:\nA Red\nB blue\n\nReply with the option code only."));
    assert_eq!(groups, [vec![30, 31], vec![32, 33]]);
    let mut logits = [0f32; 34];
    logits[31] = 5.;
    logits[32] = 2.;
    assert_eq!(readout(&groups, &logits).unwrap(), [5., 2.]);
    let (score, levels) = q[2].chat(&Mock, None, "").unwrap();
    assert!(score.contains("0 bad\n1 ok\n2 good\n\nReply with a single digit 0-2 only."));
    assert_eq!(levels, [vec![40], vec![41], vec![42]]);
}

#[test]
fn stable_softmax_and_answer_order() {
    assert_eq!(softmax(&[10000., 10000.]).unwrap(), [0.5, 0.5]);
    assert!(softmax(&[f64::NEG_INFINITY; 2]).is_err());
    let q = prompts();
    for (model, z) in [(Model::Omni, [-2., 4.]), (Model::Three, [4., -2.])] {
        assert!(matches!(q[0].answer(&z,model).unwrap(),Answer::Noul{noul,..} if noul>0.99));
    }
    assert!(
        matches!(q[1].answer(&[5.,0.],Model::Three).unwrap(),Answer::Choice{choice,..} if choice=="red")
    );
    let Answer::Score {
        score,
        legend: Some(legend),
        ..
    } = q[2].answer(&[0., 0., 10.], Model::Three).unwrap()
    else {
        panic!()
    };
    assert!(score > 1.99);
    assert_eq!(
        Value::Object(legend),
        json!({"0":"bad","1":"ok","2":"good"})
    );
}
