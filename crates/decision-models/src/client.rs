use std::{env, fmt, time::Duration};

use serde::de::DeserializeOwned;
use ureq::{Agent, http};

use super::*;

pub const DEFAULT_MODEL: &str = "~typesafe/jev-latest";

#[derive(Clone, Debug)]
pub struct OpenRouter(Http);

impl OpenRouter {
    /// An empty key allows public model discovery only.
    pub fn new(key: impl Into<String>) -> Self {
        Self(Http::new(
            "https://openrouter.ai/api/v1".into(),
            DEFAULT_MODEL.into(),
            key.into(),
        ))
    }

    pub fn from_env() -> Result<Self, Error> {
        Ok(Self::new(required("OPENROUTER_API_KEY")?))
    }

    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.0.base = url.into();
        self
    }

    pub fn default_model(mut self, model: impl Into<String>) -> Self {
        self.0.model = model.into();
        self
    }
}

impl DecisionProvider for OpenRouter {
    fn decide(&self, request: &Request) -> Result<Response, Error> {
        if self.0.key.is_empty() {
            return Err(Error::MissingConfig("OPENROUTER_API_KEY"));
        }
        self.0.post("/decisions", request)
    }

    fn models(&self) -> Result<Option<Vec<ModelInfo>>, Error> {
        #[derive(Deserialize)]
        struct List {
            data: Vec<Entry>,
        }
        #[derive(Deserialize)]
        struct Entry {
            id: String,
            name: Option<String>,
            context_length: Option<u64>,
            architecture: Option<Architecture>,
            pricing: Option<Fields>,
            endpoints: Option<Vec<String>>,
        }
        #[derive(Deserialize)]
        struct Architecture {
            input_modalities: Option<Vec<String>>,
        }

        // Some chat models answer only value questions. Keep discovery order.
        let mut models = IndexMap::new();
        for (path, judgments) in [
            ("/models?output_modalities=decisions", true),
            ("/models?endpoints=/api/alpha/extractions", false),
        ] {
            let list: List = self.0.send(path, None)?;
            for entry in list.data {
                let info = models.entry(entry.id.clone()).or_insert_with(|| ModelInfo {
                    id: entry.id,
                    name: entry.name,
                    context_length: entry.context_length,
                    input_modalities: entry
                        .architecture
                        .and_then(|a| a.input_modalities)
                        .unwrap_or_default(),
                    pricing: entry.pricing.unwrap_or_default(),
                    ..Default::default()
                });
                let endpoints = entry.endpoints.unwrap_or_default();
                info.judgments |= judgments || endpoints.iter().any(|e| e == "/api/v1/decisions");
                info.values |=
                    !judgments || endpoints.iter().any(|e| e == "/api/alpha/extractions");
            }
        }
        Ok(Some(models.into_values().collect()))
    }
}

#[derive(Clone, Debug)]
pub struct SystemOne(Http);

impl SystemOne {
    /// Uses no credentials unless supplied with [`Self::api_key`].
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self(Http::new(base_url.into(), model.into(), String::new()))
    }

    pub fn api_key(mut self, key: impl Into<String>) -> Self {
        self.0.key = key.into();
        self
    }

    pub fn from_env(model: impl Into<String>) -> Result<Self, Error> {
        Ok(Self::new(required("SYSTEM_ONE_BASE_URL")?, model)
            .api_key(env::var("SYSTEM_ONE_API_KEY").unwrap_or_default()))
    }
}

impl DecisionProvider for SystemOne {
    fn decide(&self, request: &Request) -> Result<Response, Error> {
        let media = request
            .state
            .as_ref()
            .and_then(Value::as_array)
            .is_some_and(|parts| {
                parts.iter().any(|p| {
                    matches!(
                        p["type"].as_str(),
                        Some("image_url" | "input_audio" | "video_url" | "file")
                    )
                })
            });
        if media || request.assets.as_ref().is_some_and(|a| !a.is_empty()) {
            return Err(Error::InvalidRequest(
                "System One does not accept media".into(),
            ));
        }
        let path = if self.0.base.trim_end_matches('/').ends_with("/v1") {
            "/systemone"
        } else {
            "/v1/systemone"
        };
        self.0.post(path, request)
    }
}

fn required(name: &'static str) -> Result<String, Error> {
    env::var(name)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or(Error::MissingConfig(name))
}

#[derive(Clone)]
struct Http {
    agent: Agent,
    base: String,
    model: String,
    key: String,
}

impl fmt::Debug for Http {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Http").finish_non_exhaustive()
    }
}

impl Http {
    fn new(base: String, model: String, key: String) -> Self {
        let agent = Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(60)))
            .build()
            .into();
        Self {
            agent,
            base,
            model,
            key,
        }
    }

    fn post(&self, path: &str, request: &Request) -> Result<Response, Error> {
        if request.questions.is_empty() {
            return Err(Error::InvalidRequest(
                "expected at least one question".into(),
            ));
        }
        let mut body =
            serde_json::to_value(request).map_err(|e| Error::InvalidRequest(e.to_string()))?;
        // ACP metadata is private to the client and agent.
        body.as_object_mut().unwrap().remove("_meta");
        if request.model.as_deref().is_none_or(str::is_empty) {
            body["model"] = self.model.clone().into();
        }
        self.send(path, Some(body))
    }

    fn redact(&self, text: &str) -> String {
        if self.key.is_empty() {
            text.into()
        } else {
            text.replace(&self.key, "[redacted]")
        }
    }

    fn send<T: DeserializeOwned>(&self, path: &str, body: Option<Value>) -> Result<T, Error> {
        let url = format!("{}{path}", self.base.trim_end_matches('/'));
        let mut builder = if body.is_some() {
            http::Request::post(url).header("content-type", "application/json")
        } else {
            http::Request::get(url)
        };
        if !self.key.is_empty() {
            let mut auth = http::HeaderValue::from_str(&format!("Bearer {}", self.key))
                .map_err(|_| Error::InvalidRequest("invalid bearer token".into()))?;
            auth.set_sensitive(true);
            builder = builder.header("authorization", auth);
        }
        let request = builder
            .body(body.map(|v| v.to_string()).unwrap_or_default())
            .map_err(|_| Error::InvalidRequest("invalid request URL".into()))?;
        let transport = |e: ureq::Error| Error::Transport(self.redact(&e.to_string()));
        let mut response = self.agent.run(request).map_err(transport)?;
        let status = response.status();
        let data = response.body_mut().read_to_string().map_err(transport)?;
        if !status.is_success() {
            let json: Value = serde_json::from_str(&data).unwrap_or_default();
            let error = json.get("error").unwrap_or(&json);
            let message = self.redact(
                error["message"]
                    .as_str()
                    .or_else(|| error.as_str())
                    .unwrap_or(&data),
            );
            if status.as_u16() == 429 {
                return Err(Error::RateLimited { message });
            }
            let accepted_question_types = error["metadata"]["accepted_question_types"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|s| self.redact(s))
                .collect();
            return Err(Error::Http {
                status: status.as_u16(),
                message,
                accepted_question_types,
            });
        }
        serde_json::from_str(&data).map_err(|e| Error::InvalidResponse(self.redact(&e.to_string())))
    }
}
