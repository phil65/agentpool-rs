//! Liquid AI D1 on the ONNX Runtime CPU execution provider.
mod cache;
mod inference;
mod prompt;
mod vision;

use std::{path::PathBuf, sync::Mutex};

use crate::{DecisionProvider, Error, ModelInfo, Request, Response};
use cache::Cache;
use ort::session::Session;
use tokenizers::Tokenizer;

fn failure(e: impl std::fmt::Display) -> Error {
    Error::Local(e.to_string())
}

impl From<ort::Error> for Error {
    fn from(e: ort::Error) -> Self {
        failure(e)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Model {
    Omni,
    Three,
}

impl Model {
    fn id(self) -> &'static str {
        match self {
            Self::Omni => "d1-omni-600m",
            Self::Three => "d1-3b",
        }
    }
    fn repo(self) -> &'static str {
        match self {
            Self::Omni => "d1-omni-600M-ONNX",
            Self::Three => "d1-3B-ONNX",
        }
    }
    fn context(self) -> usize {
        match self {
            Self::Omni => 16384,
            Self::Three => 32768,
        }
    }

    fn resolve(model: Option<&str>) -> Result<Self, Error> {
        match model
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "" | "d1-omni-600m" | "liquidai/d1-omni-600m" | "onnx-community/d1-omni-600m-onnx" => {
                Ok(Self::Omni)
            }
            "d1-3b" | "liquidai/d1-3b" | "onnx-community/d1-3b-onnx" => Ok(Self::Three),
            _ => Err(Error::InvalidRequest(
                "expected d1-omni-600m or d1-3b".into(),
            )),
        }
    }
}

/// Lazy CPU provider. Reuse it to keep sessions warm. Each model runs one
/// request at a time and loads its vision encoder only on the first image.
#[derive(Default)]
pub struct Local {
    root: Option<PathBuf>,
    omni: Mutex<Option<Engine>>,
    three: Mutex<Option<Engine>>,
}

impl Local {
    pub fn with_cache_dir(root: impl Into<PathBuf>) -> Self {
        Self {
            root: Some(root.into()),
            ..Self::default()
        }
    }
}

impl DecisionProvider for Local {
    fn models(&self) -> Result<Option<Vec<ModelInfo>>, Error> {
        Ok(Some(
            [Model::Omni, Model::Three]
                .into_iter()
                .map(|model| ModelInfo {
                    id: model.id().into(),
                    name: Some(format!("Liquid {} (local)", model.id())),
                    context_length: Some(model.context() as u64),
                    input_modalities: vec!["text".into(), "image".into()],
                    judgments: true,
                    ..Default::default()
                })
                .collect(),
        ))
    }

    fn decide(&self, request: &Request) -> Result<Response, Error> {
        let model = Model::resolve(request.model.as_deref())?;
        let questions = prompt::normalize(&request.questions, model)?;
        let (state, images) = vision::media(request, model)?;
        let slot = match model {
            Model::Omni => &self.omni,
            Model::Three => &self.three,
        };
        let mut slot = slot.lock().map_err(|_| failure("session lock poisoned"))?;
        if slot.is_none() {
            let root = self
                .root
                .clone()
                .or_else(|| dirs::cache_dir().map(|p| p.join("decision-models")))
                .ok_or(Error::MissingConfig("local model cache directory"))?;
            *slot = Some(Engine::load(Cache::new(&root, model)?, model)?);
        }
        slot.as_mut()
            .unwrap()
            .run(model, &questions, state.as_ref(), images)
    }
}

struct Engine {
    cache: Cache,
    tokenizer: Tokenizer,
    config: serde_json::Value,
    embed: Session,
    decision: Session,
    vision: Option<Session>,
}

impl Engine {
    fn load(cache: Cache, model: Model) -> Result<Self, Error> {
        let config =
            serde_json::from_slice(&std::fs::read(cache.file("config.json")?).map_err(failure)?)
                .map_err(failure)?;
        let tokenizer = Tokenizer::from_file(cache.file("tokenizer.json")?).map_err(failure)?;
        let (embed, decision) = match model {
            Model::Omni => ("embed_tokens_quantized", "decision_quantized"),
            Model::Three => ("embed_tokens_q4", "decoder_model_merged_q4"),
        };
        Ok(Self {
            tokenizer,
            config,
            embed: cache.session(embed)?,
            decision: cache.session(decision)?,
            vision: None,
            cache,
        })
    }
}
