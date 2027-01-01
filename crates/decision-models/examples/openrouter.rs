//! Ask OpenRouter a judgment and, with a model that takes value questions, an extraction.
//! Needs `OPENROUTER_API_KEY`. `cargo run -p decision-models --example openrouter`
use decision_models::{DecisionProvider, Error, Extract, OpenRouter, Question, Request};

fn main() -> Result<(), Error> {
    let provider = OpenRouter::from_env()?;
    let state = "My card was charged twice on 3 May, 49.90 EUR each. Please refund one charge.";
    let judgments = Request::new(state)
        .question("refund", Question::noul("The customer wants a refund."))
        .question(
            "topic",
            Question::choice(
                "What is this text mainly?",
                [
                    ("billing", "about a charge or an invoice"),
                    ("shipping", "about a delivery"),
                ],
            ),
        )
        .question(
            "anger",
            Question::score("How upset is the writer?", ["calm", "annoyed", "angry"]),
        );
    print(&provider.decide(&judgments)?);
    // Value questions need a model that takes them.
    let values = Request::new(state).model("liquid/d1.2").question(
        "amount",
        Question::ExtractNumber(Extract {
            instructions: Some("The amount of one charge".into()),
            criteria: None,
        }),
    );
    print(&provider.decide(&values)?);
    Ok(())
}

fn print(response: &decision_models::Response) {
    println!("{}", serde_json::to_string_pretty(response).unwrap());
}
