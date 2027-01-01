use decision_models::{DecisionProvider, Error, Local, Question, Request};

fn main() -> Result<(), Error> {
    let model = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "d1-omni-600m".into());
    let request = Request::new("My card was charged twice. Please refund one charge.")
        .model(model)
        .question("refund", Question::noul("The customer wants a refund."));
    let response = Local::default().decide(&request)?;
    println!("{}", serde_json::to_string_pretty(&response).unwrap());
    Ok(())
}
