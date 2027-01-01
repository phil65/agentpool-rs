#![cfg(feature = "client")]

use decision_models::*;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::thread::{self, JoinHandle};

#[derive(Debug)]
struct Seen {
    route: String,
    auth: Option<String>,
    body: Value,
}

fn server(replies: Vec<(u16, Value)>) -> (String, JoinHandle<Vec<Seen>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let mut seen = Vec::new();
        for (status, reply) in replies {
            let (mut socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&socket);
            let mut headers = reader.by_ref().lines().map(Result::unwrap);
            let route = headers.next().unwrap();
            let mut len = 0;
            let mut auth = None;
            for header in headers.take_while(|h| !h.is_empty()) {
                let (name, value) = header.split_once(':').unwrap();
                match name.to_lowercase().as_str() {
                    "authorization" => auth = Some(value.trim().to_owned()),
                    "content-length" => len = value.trim().parse().unwrap(),
                    _ => {}
                }
            }
            let mut bytes = vec![0; len];
            reader.read_exact(&mut bytes).unwrap();
            let body = if len == 0 {
                Value::Null
            } else {
                serde_json::from_slice(&bytes).unwrap()
            };
            seen.push(Seen { route, auth, body });
            let body = reply.to_string();
            write!(socket,"HTTP/1.1 {status} Test\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",body.len()).unwrap();
        }
        seen
    });
    (base, handle)
}

fn request() -> Request {
    Request::new("Charged twice").question("refund", Question::noul("Wants money back?"))
}

#[test]
fn judgments_and_default_model() {
    let reply = json!({
        "id":"gen-dec-1","model":"typesafe/jev-1.14","provider":"TypeSafe",
        "answers":{
            "risk":{"type":"noul","noul":0.0412,"confidence":0.9588,"new_field":true},
            "department":{"type":"choice","choice":"billing","probabilities":{"billing":0.9821,"technical_support":0.0142,"sales":0.0037},"confidence":0.9821},
            "urgency":{"type":"score","score":1.84,"probabilities":{"0":0.01,"1":0.14,"2":0.85},"confidence":0.85},
            "issues":{"type":"multi_choice","choices":["charge","refund"],"probabilities":{"charge":1.0,"refund":0.9022,"delivery":0.0},"confidence":0.9022},
            "damage_area":{"type":"box","box":{"top":0.42,"bottom":0.68,"left":0.15,"right":0.48},"confidence":0.941},
            "flagged":{"type":"refusal"},
            "future":{"type":"future","result":{"new":true}}
        },
        "usage":{"input_tokens":128,"output_tokens":0,"cost":0.0000384,"input_tokens_details":{"cached_tokens":0}}
    });
    let wire = json!({
        "state":["Photo",{"type":"image_url","image_url":{"url":"data:image/jpeg;base64,AAAA"}}],
        "questions":{
            "risk":{"type":"predicate","criteria":{"true":"bad","false":"good"}},
            "department":{"type":"choice","criteria":{"billing":"money","sales":null}},
            "urgency":{"type":"score","criteria":["low","medium","high"]},
            "issues":{"type":"multi_choice","criteria":{"charge":"Double","refund":"Wants refund"}},
            "damage_area":{"type":"box","instructions":"Locate the dent."},
            "flagged":{"type":"noul","instructions":{"test":"yes"}},
            "future":{"type":"future","other":[1]}
        },
        "session_id":"abc","provider":{"options":{}},"trace":{"a":1},"user":"u1"
    });
    let mut req: Request = serde_json::from_value(wire.clone()).unwrap();
    assert!(matches!(req.questions["future"], Question::Unknown(_)));
    req.extra.insert("_meta".into(), json!({"private":1}));
    let (base, handle) = server(vec![(200, reply.clone())]);
    let response = OpenRouter::new("token")
        .base_url(format!("{base}api/v1///"))
        .decide(&req)
        .unwrap();
    let seen = &handle.join().unwrap()[0];
    assert_eq!(seen.route, "POST /api/v1/decisions HTTP/1.1");
    assert_eq!(seen.auth.as_deref(), Some("Bearer token"));
    let mut expected = wire;
    expected["model"] = json!("~typesafe/jev-latest");
    assert_eq!(seen.body, expected);
    assert_eq!(serde_json::to_value(&response).unwrap(), reply);
    let a = response.answers;
    assert!(matches!(a["risk"], Answer::Noul { .. }));
    assert!(matches!(a["department"], Answer::Choice { .. }));
    assert!(matches!(a["urgency"], Answer::Score { .. }));
    assert!(matches!(a["issues"], Answer::MultiChoice { .. }));
    assert!(matches!(a["damage_area"], Answer::Box { .. }));
    assert!(matches!(a["flagged"], Answer::Refusal { .. }));
    assert!(matches!(a["future"], Answer::Unknown(_)));
}

#[test]
fn values_nulls_and_assets() {
    let wire = json!({
        "model":"mixed","assets":{"scan":{"type":"image","format":"png","data_base64":"AAAA"}},
        "reference_date":"2026-09-02",
        "questions":{
            "name":{"type":"extract_text","instructions":"Customer"},
            "total":{"type":"extract_number","criteria":{"unit":"USD","decimals":2}},
            "due":{"type":"extract_date","criteria":{"null_threshold":0.3}},
            "start":{"type":"extract_time"},
            "end":{"type":"extract_datetime"},
            "delay":{"type":"extract_duration","criteria":{"unit":"day","integer":true}},
            "people":{"type":"multi_extract_text"},
            "numbers":{"type":"multi_extract_number"},
            "dates":{"type":"multi_extract_date"},
            "paid":{"type":"extract_estimate","criteria":{"min":0.0,"max":90.0,"step":1.0,"scale":"linear"}},
            "next":{"type":"extract_forecast","criteria":{"min":"2026-01-01","max":"2027-01-01","step":"month","horizon":2,"interval":"month"}}
        }
    });
    let reply = json!({"model":"mixed","truncated":false,"state_text":"…","answers":{
        "name":{"type":"extract_text","value":null,"guess":"Dana","p_null":0.83,"new":1},
        "total":{"type":"extract_number","value":1080.0,"span":[20,25],"p_null":0.01},
        "due":{"type":"extract_date","value":"2026-10-02"},
        "start":{"type":"extract_time","value":"07:00"},
        "end":{"type":"extract_datetime","value":"2026-10-02T18:00"},
        "delay":{"type":"extract_duration","value":2.0,"unit":"day"},
        "people":{"type":"multi_extract_text","value":["Dana","Priya"],"spans":[[0,4],null]},
        "numbers":{"type":"multi_extract_number","value":[1.0,2.0]},
        "dates":{"type":"multi_extract_date","value":null},
        "paid":{"type":"extract_estimate","value":12.0,"p10":3.0,"p90":30.0,"quantiles":[1.0,5.0]},
        "next":{"type":"extract_forecast","value":["2026-09-02","2026-10-02"],"steps":[{"value":"2026-09-02"},{"value":"2026-10-02"}]}
    }});
    let (base, handle) = server(vec![(200, reply.clone())]);
    let req: Request = serde_json::from_value(wire.clone()).unwrap();
    assert!(
        req.questions
            .values()
            .all(|q| !matches!(q, Question::Unknown(_)))
    );
    let res = OpenRouter::new("key")
        .base_url(base)
        .default_model("other")
        .decide(&req)
        .unwrap();
    assert_eq!(handle.join().unwrap()[0].body, wire);
    assert_eq!(serde_json::to_value(&res).unwrap(), reply);
    let a = res.answers;
    assert!(matches!(
        a["name"],
        Answer::ExtractText(Extraction { value: None, .. })
    ));
    assert!(matches!(
        a["total"],
        Answer::ExtractNumber(Extraction {
            value: Some(1080.0),
            ..
        })
    ));
    assert!(matches!(a["due"], Answer::ExtractDate(_)));
    assert!(matches!(a["start"], Answer::ExtractTime(_)));
    assert!(matches!(a["end"], Answer::ExtractDatetime(_)));
    assert!(matches!(a["delay"], Answer::ExtractDuration(_)));
    assert!(matches!(a["people"], Answer::MultiExtractText(_)));
    assert!(matches!(a["numbers"], Answer::MultiExtractNumber(_)));
    assert!(matches!(a["dates"], Answer::MultiExtractDate(_)));
    assert!(matches!(a["paid"], Answer::ExtractEstimate(_)));
    assert!(matches!(a["next"], Answer::ExtractForecast(_)));
}

#[test]
fn system_one_accepts_both_base_urls_and_optional_auth() {
    let reply = json!({"model":"resolved","answers":{"refund":{"type":"noul","noul":0.6}},"usage":{"input_tokens":4}});
    let (base, handle) = server(vec![(200, reply.clone()), (200, reply)]);
    let server = SystemOne::new(&base, "clm-latest");
    assert!(server.models().unwrap().is_none());
    let result = server.decide(&request()).unwrap();
    assert_eq!(result.model, "resolved");
    assert_eq!(result.usage.unwrap().cost, None);
    SystemOne::new(format!("{base}v1/"), "m")
        .api_key("auth")
        .decide(&request().model("other"))
        .unwrap();
    let seen = handle.join().unwrap();
    for req in &seen {
        assert_eq!(req.route, "POST /v1/systemone HTTP/1.1");
    }
    assert_eq!(seen[0].auth, None);
    assert_eq!(
        seen[0].body,
        json!({"model":"clm-latest","state":"Charged twice","questions":{"refund":{"type":"noul","instructions":"Wants money back?"}}})
    );
    assert_eq!(seen[1].auth.as_deref(), Some("Bearer auth"));
    assert_eq!(seen[1].body["model"], "other");
}

#[test]
fn discovery_merges_models_without_a_key() {
    let both = json!({"id":"both","architecture":{"input_modalities":["image"]},"endpoints":["/api/v1/decisions","/api/alpha/extractions"]});
    let (base, handle) = server(vec![
        (200, json!({"data":[{"id":"j"},both]})),
        (200, json!({"data":[both,{"id":"v"}]})),
    ]);
    let models = OpenRouter::new("")
        .base_url(base)
        .models()
        .unwrap()
        .unwrap();
    let seen = handle.join().unwrap();
    assert_eq!(
        seen[0].route,
        "GET /models?output_modalities=decisions HTTP/1.1"
    );
    assert_eq!(
        seen[1].route,
        "GET /models?endpoints=/api/alpha/extractions HTTP/1.1"
    );
    assert_eq!(seen[0].auth, None);
    assert_eq!(models[1].input_modalities, ["image"]);
    assert_eq!(
        models
            .iter()
            .map(|m| (m.id.as_str(), m.judgments, m.values))
            .collect::<Vec<_>>(),
        [("j", true, false), ("both", true, true), ("v", false, true)]
    );
}

#[test]
fn failures_and_echoed_credentials() {
    let secret = "sk-test-123";
    let (base, handle) = server(vec![
        (
            400,
            json!({"error":{"message":"accepts noul only","metadata":{"accepted_question_types":["noul"]}}}),
        ),
        (429, json!({"error":{"message":"retry later"}})),
        (
            403,
            json!({"error":{"message":format!("Bearer {secret}"),"metadata":{"accepted_question_types":[secret]}}}),
        ),
        (200, json!({"model":"test"})),
    ]);
    let client = OpenRouter::new(secret).base_url(&base);
    assert!(!format!("{client:?}").contains(secret));
    assert!(matches!(
        client.decide(&Request::default()),
        Err(Error::InvalidRequest(_))
    ));
    assert!(matches!(
        OpenRouter::new("").decide(&request()),
        Err(Error::MissingConfig(_))
    ));
    assert!(
        matches!(client.decide(&request()), Err(Error::Http{status:400,message,accepted_question_types}) if message=="accepts noul only" && accepted_question_types==["noul"])
    );
    assert!(
        matches!(client.decide(&request()), Err(Error::RateLimited{message}) if message=="retry later")
    );
    let system = SystemOne::new(base, "model").api_key(secret);
    let err = system.decide(&request()).unwrap_err();
    assert!(!format!("{system:?} {err} {err:?}").contains(secret));
    assert!(matches!(
        client.decide(&request()),
        Err(Error::InvalidResponse(_))
    ));
    handle.join().unwrap();
    let err = client.decide(&request()).unwrap_err();
    assert!(matches!(err, Error::Transport(_)));
    assert!(!format!("{err} {err:?}").contains(secret));
}
