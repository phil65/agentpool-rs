#![cfg_attr(feature = "client", doc = include_str!("../README.md"))]
#![forbid(unsafe_code)]

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use serde_with::skip_serializing_none;

mod answer;
#[cfg(feature = "local")]
mod local;
mod question;
pub use answer::*;
#[cfg(feature = "local")]
pub use local::Local;
pub use question::*;

#[cfg(feature = "client")]
mod client;
#[cfg(feature = "client")]
pub use client::*;

pub type Fields = Map<String, Value>;
pub type Questions = IndexMap<String, Question>;
pub type Answers = IndexMap<String, Answer>;

/// An extension that can be forwarded without interpreting its fields.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Unknown {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(flatten)]
    pub fields: Fields,
}

#[skip_serializing_none]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Asset {
    #[serde(rename = "type")]
    pub kind: Option<AssetType>,
    pub format: Format,
    pub data_base64: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AssetType {
    Image,
    Document,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Png,
    Jpg,
    Jpeg,
    Webp,
    Pdf,
}

#[skip_serializing_none]
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub model: Option<String>,
    /// Text, a JSON object or a sequence of text and media parts. May be omitted for assets alone.
    pub state: Option<Value>,
    pub questions: Questions,
    pub assets: Option<IndexMap<String, Asset>>,
    pub reference_date: Option<String>,
    pub provider: Option<Fields>,
    pub session_id: Option<String>,
    pub trace: Option<Fields>,
    pub user: Option<String>,
    #[serde(flatten)]
    pub extra: Fields,
}

impl Request {
    pub fn new(state: impl Into<Value>) -> Self {
        Self {
            state: Some(state.into()),
            ..Self::default()
        }
    }

    pub fn question(mut self, name: impl Into<String>, question: Question) -> Self {
        self.questions.insert(name.into(), question);
        self
    }

    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }
}

#[skip_serializing_none]
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub model: String,
    pub answers: Answers,
    pub usage: Option<Usage>,
    pub id: Option<String>,
    pub provider: Option<String>,
    pub truncated: Option<bool>,
    pub state_text: Option<String>,
    pub annotations: Option<Vec<Value>>,
    #[serde(flatten)]
    pub extra: Fields,
}

#[skip_serializing_none]
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// USD charged by the backend, if reported.
    pub cost: Option<f64>,
    pub state_tokens: Option<u64>,
    pub image_tokens: Option<u64>,
    pub schema_tokens: Option<u64>,
    pub passes: Option<u64>,
    #[serde(flatten)]
    pub extra: Fields,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelInfo {
    pub id: String,
    pub name: Option<String>,
    pub context_length: Option<u64>,
    pub input_modalities: Vec<String>,
    pub judgments: bool,
    pub values: bool,
    /// OpenRouter prices are decimal strings per token or request.
    pub pricing: Fields,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[cfg(feature = "local")]
    #[error("local model: {0}")]
    Local(String),
    #[error("unsupported question {name:?}, accepted types: {accepted_question_types:?}")]
    Unsupported {
        name: String,
        accepted_question_types: &'static [&'static str],
    },
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("invalid response: {0}")]
    InvalidResponse(String),
    #[error("HTTP {status}: {message}")]
    Http {
        status: u16,
        message: String,
        accepted_question_types: Vec<String>,
    },
    #[error("HTTP 429: {message}")]
    RateLimited { message: String },
    #[error("transport error: {0}")]
    Transport(String),
    #[error("missing configuration: {0}")]
    MissingConfig(&'static str),
}

/// A blocking, shareable backend. A refusal is a successful response with an
/// [`Answer::Refusal`] for the question the model declined.
pub trait DecisionProvider: Send + Sync {
    fn decide(&self, request: &Request) -> Result<Response, Error>;

    /// `None` if this service has no model discovery API.
    fn models(&self) -> Result<Option<Vec<ModelInfo>>, Error> {
        Ok(None)
    }
}
