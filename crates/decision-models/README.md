# decision-models

A decision model reads a state (text, structured data or images) and a map of named questions.
It gives each question a typed answer, such as a probability, a label or a date.
Small models can answer several questions in one forward pass without generating prose.

This private workspace crate has no dependency on the app or ACP. The default `client` feature
provides blocking HTTP clients. Disable default features for just the types and the
`DecisionProvider` trait. Share a provider across threads for independent states. There are
no automatic retries or cached answers.

## OpenRouter

```rust,no_run
use decision_models::{Answer, DecisionProvider, Error, OpenRouter, Question, Request};

fn main() -> Result<(), Error> {
    let provider = OpenRouter::from_env()?;
    let request = Request::new("My card was charged twice. Please refund one charge.")
        .question("refund", Question::noul("The customer wants a refund."))
        .question("team", Question::choice("Who handles this?", [
            ("billing", "Payments"), ("support", "Technical issues"),
        ]));
    let response = provider.decide(&request)?;
    match response.answers.get("refund") {
        Some(Answer::Noul { noul, .. }) => println!("P(refund) = {noul}"),
        Some(Answer::Refusal { .. }) => println!("Model declined. Review manually."),
        _ => println!("Missing or unexpected answer. Review manually."),
    }
    Ok(())
}
```

Use `OPENROUTER_API_KEY` or `OpenRouter::new(key)`. The default is `~typesafe/jev-latest`.
For value questions select a model that supports them, for example
`request.model("liquid/d1.2")`. A request overrides the provider's `default_model`.
`OpenRouter::new("").models()?` lists public models without a key, merging judgments and
values by ID. Even a model listed for both may lack a single endpoint that accepts a
mixed request. Check `Error::Http { status: 400, message, accepted_question_types }`
for the server's explanation. HTTP 429 becomes `Error::RateLimited`, connection failures
become `Error::Transport`.

## System One

```rust,no_run
use decision_models::{DecisionProvider, Error, Question, Request, SystemOne};

fn main() -> Result<(), Error> {
    let provider = SystemOne::new("http://localhost:11434", "clm-latest");
    let request = Request::new("Please call today.")
        .question("urgency", Question::score("How urgent?", ["routine", "soon", "now"]));
    println!("{:?}", provider.decide(&request)?.answers);
    Ok(())
}
```

Supply the name served by your server. The URL can end in `/v1`. The client posts to
`/v1/systemone` with optional bearer auth via `.api_key(key)`. `SystemOne::from_env(model)`
reads `SYSTEM_ONE_BASE_URL` and optional `SYSTEM_ONE_API_KEY`. Use text or JSON state and
give each question instructions. System One has no standard model listing and takes
no media. Its standard judgments are `noul`, `choice` and `score`.

## Questions and answers

The JSON is the [OpenRouter Decisions format](https://openrouter.ai/docs/guides/features/decisions).
You can also deserialize a `Request` with `serde_json::from_str`. Name questions with 1–64
ASCII letters, digits, underscores or hyphens. Unknown types carry their original tag and
fields in `Question::Unknown` and `Answer::Unknown`. Additional answer fields such as
judgment evidence are kept in `extra`.

| Question type | Criteria | Answer |
| --- | --- | --- |
| `noul`, `predicate` | Optional true/false guidance | Probability of true, returned as `noul` |
| `choice` | Option names and descriptions | Winning name |
| `multi_choice` | Option names and descriptions | All matching names, possibly none |
| `score` | Ordered levels | Expected zero-based level, possibly fractional |
| `box` | Name the image and target in instructions | Top, bottom, left and right as fractions |
| `extract_text` | Optional unit, null threshold | Text |
| `extract_number`, `extract_duration` | Optional unit, integer, decimals, null threshold | Number in the requested unit |
| `extract_date`, `extract_time`, `extract_datetime` | Optional unit, null threshold | ISO text |
| `multi_extract_text`, `multi_extract_number`, `multi_extract_date` | Settings depend on model | List of the corresponding values |
| `extract_estimate` | Min and max, optional step, scale and unit | Number or date distribution |
| `extract_forecast` | As for estimate, plus horizon and interval | Values and distributions per step |

For judgments, use inline `image_url` parts or named PNG/JPEG `assets` with `format` and
`data_base64`. Value questions use assets for media and some providers accept WebP or PDF.
`reference_date` (YYYY-MM-DD) anchors missing years on supported models. Liquid rejects it.

A probability measures uncertainty. Choose a threshold using examples and the cost of
a mistake. A refusal, missing answer or unexpected type needs separate handling and
never counts as “no”. For an extraction, `value: null` means the value wasn't found,
even if the model provided a `guess`. Multi-choice probabilities are independent.

A short hosted request can cost around $0.00002. Prices vary by model and input size.
Group questions about one state to share its cost. Read `response.usage` for tokens
and `usage.cost` for the actual USD charge when reported. Missing cost means unknown.
Hosted requests send the state and assets to the provider, so keep secrets out of them.

## Local CPU inference

Enable the optional `local` feature and install a shared ONNX Runtime library with
API 23 or newer. Set `ORT_DYLIB_PATH` to its absolute path if the loader can't find
it by name. The model-free tests and model listing need neither the library nor weights.

```rust,no_run
# #[cfg(feature = "local")]
# fn main() -> Result<(), decision_models::Error> {
use decision_models::{DecisionProvider, Local, Question, Request};

let provider = Local::default();
let request = Request::new("My card was charged twice. Please refund one charge.")
    .question("refund", Question::noul("The customer wants a refund."));
println!("{:?}", provider.decide(&request)?.answers);
# Ok(())
# }
# #[cfg(not(feature = "local"))]
# fn main() {}
```

Run the example or the opt-in smoke tests from the workspace root.

```sh
cargo run -p decision-models --features local --example local
cargo run -p decision-models --features local --example local -- d1-3b
cargo test -p decision-models --features local --test local real_local_decision -- --ignored
cargo test -p decision-models --features local --test local real_local_images -- --ignored
```

On first use the provider downloads the tokenizer, config, ONNX graphs and external
weights from Hugging Face. It streams into the platform cache under `decision-models`
(on Linux, `$XDG_CACHE_HOME/decision-models` or `~/.cache/decision-models`). Use
`Local::with_cache_dir(path)` to choose another persistent directory. Each revision has
its own directory. The vision files download only when the model first sees an image.

| Model | First text request, bytes | Additional vision files, bytes |
| --- | ---: | ---: |
| [d1-omni-600m](https://huggingface.co/onnx-community/d1-omni-600M-ONNX) (default, Q8) | 411,014,038 | 188,624,380 |
| [d1-3b](https://huggingface.co/onnx-community/d1-3B-ONNX) (Q4) | 1,947,724,482 | 495,782,502 |

The local provider accepts `noul`, `predicate`, `choice` and `score`. It reads PNG, JPEG
and WebP assets and base64 `data:image/` parts. It never fetches image URLs. Omni
takes one image and batches questions in one pass. Check `truncated` for clipped state.
3B takes multiple images, supports up to ten score levels and runs once per question.
Its decoder produces logits for every token, so long inputs can require substantial RAM.
Reuse the provider to keep loaded sessions. Calls to the same model on one provider
are serialized. Local inference has no API charge.

Check each kind of question on representative inputs. In a smoke test on a red square,
Omni gave “The image is red” a probability above 0.99 but chose blue when offered
blue, red and green. Even high-confidence answers can disagree.
