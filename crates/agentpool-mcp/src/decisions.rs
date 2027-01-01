//! Decision models do blocking I/O or inference. Keep both off the server runtime.
use std::path::PathBuf;

use agentpool_core::secrets;
use anyhow::{Context as _, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use decision_models::{
    Asset, AssetType, DecisionProvider, Format, OpenRouter, Request, Response, SystemOne,
};
use rmcp::handler::server::common::schema_for_type;
use rmcp::model::{Tool, ToolAnnotations};
use serde::Deserialize;
use serde_json::json;

pub const NAME: &str = "decide";
pub const LIST: &str = "decision_models";
const ACCOUNT: &str = "decisions/openrouter";

#[derive(Deserialize)]
pub struct Decide {
    cwd: Option<PathBuf>,
    #[serde(default)]
    files: Vec<PathBuf>,
    #[serde(flatten)]
    request: Request,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct List {
    /// Words that must all occur in the model ID or name.
    search: Option<String>,
    /// From 1, with 50 models per page. Follow `next_page` for more.
    page: Option<usize>,
}

pub fn list_tool() -> Tool {
    Tool::new(
        LIST,
        "List OpenRouter and available local models for `decide`. Pass back `model`. \
         `system-one:` has no list. `values` only says whether a model takes value questions at all, \
         and a wrong type gets an error listing the types the provider says it accepts.",
        schema_for_type::<List>(),
    )
    .with_annotations(ToolAnnotations::new().read_only(true))
}

pub async fn list(request: List) -> Result<String> {
    tokio::task::spawn_blocking(move || {
        let search = request.search.unwrap_or_default().to_lowercase();
        let mut models = Vec::new();
        let mut add = |provider: &dyn DecisionProvider, prefix: &str| -> Result<()> {
            for m in provider.models()?.unwrap_or_default() {
                let model = format!("{prefix}{}", m.id);
                let text = format!("{model} {}", m.name.as_deref().unwrap_or_default()).to_lowercase();
                if search.split_whitespace().all(|word| text.contains(word)) {
                    models.push(json!({
                        "model": model, "id": m.id, "name": m.name, "context_length": m.context_length,
                        "input_modalities": m.input_modalities, "judgments": m.judgments,
                        "values": m.values, "pricing": m.pricing
                    }));
                }
            }
            Ok(())
        };
        add(&openrouter(String::new()), "")?;
        #[cfg(feature = "local-decisions")]
        add(&decision_models::Local::default(), "local:")?;

        let page = request.page.unwrap_or(1).max(1);
        let size = crate::server::PAGE_SIZE;
        let start = (page - 1).saturating_mul(size).min(models.len());
        let end = (start + size).min(models.len());
        let mut result = json!({"models": &models[start..end], "total": models.len()});
        if end < models.len() {
            result["next_page"] = json!(page + 1);
        }
        Ok(result.to_string())
    }).await?
}

pub fn tool() -> Tool {
    let schema = json!({
        "type":"object", "required":["questions"],
        "properties":{
            "state":{},
            "questions":{"type":"object","minProperties":1},
            "model":{"type":"string","description":"An OpenRouter ID (default ~typesafe/jev-latest), system-one:<model> or local:<id>."},
            "files":{"type":"array","items":{"type":"string"},"description":"PNG, JPEG or WebP paths, absolute or relative to cwd. Each file name becomes an asset name."},
            "cwd":{"type":"string","description":"Absolute folder for relative paths."},
            "assets":{"type":"object"}, "reference_date":{"type":"string"},
            "provider":{"type":"object"}, "session_id":{"type":"string"},
            "trace":{"type":"object"}, "user":{"type":"string"}
        }
    });
    Tool::new(
        NAME,
        r#"Classify, route or extract data with a decision model. Fast and nearly free. Hosted models receive your state and files. Ask several questions at once, for example {"state":"Build a mesh","questions":{"mesh":{"type":"noul","instructions":"Needs 3D."},"team":{"type":"choice","instructions":"Who builds it?","criteria":{"cad":"3D","web":"Sites"}}}}. Read answers.mesh.noul as a probability. See crates/decision-models/README.md for more."#,
        schema.as_object().unwrap().clone(),
    )
}

pub async fn decide(mut call: Decide, folder: Option<PathBuf>) -> Result<String> {
    tokio::task::spawn_blocking(move || {
        let cwd = call.cwd.or(folder);
        if cwd.as_ref().is_some_and(|p| !p.is_absolute()) {
            bail!("Give an absolute path for `cwd`.");
        }
        for file in call.files {
            let path = if file.is_absolute() {
                file
            } else {
                cwd.as_ref()
                    .context("Give a `cwd` for relative image paths.")?
                    .join(file)
            };
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .context("Give an image file name.")?;
            let assets = call.request.assets.get_or_insert_default();
            if assets.contains_key(name) {
                bail!("Two assets named `{name}`. Give them different file names.");
            }
            let format = match path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str()
            {
                "png" => Format::Png,
                "jpg" | "jpeg" => Format::Jpeg,
                "webp" => Format::Webp,
                _ => bail!("Use a PNG, JPEG or WebP image for `{name}`."),
            };
            let bytes =
                std::fs::read(&path).with_context(|| format!("Cannot read {}", path.display()))?;
            assets.insert(
                name.into(),
                Asset {
                    kind: Some(AssetType::Image),
                    format,
                    data_base64: STANDARD.encode(bytes),
                },
            );
        }
        let answer = answer(call.request).map_err(|error| {
            if let Some(decision_models::Error::Http {
                accepted_question_types,
                ..
            }) = error.downcast_ref()
                && !accepted_question_types.is_empty()
            {
                return anyhow::anyhow!(
                    "{error}. Accepted question types: {}.",
                    accepted_question_types.join(", ")
                );
            }
            error
        })?;
        Ok(serde_json::to_string(&answer)?)
    })
    .await?
}

fn answer(mut request: Request) -> Result<Response> {
    let model = request.model.as_deref().unwrap_or_default();
    if let Some(id) = model.strip_prefix("system-one:") {
        let provider = SystemOne::from_env(id)?;
        if let Ok(key) = std::env::var("SYSTEM_ONE_API_KEY") {
            crate::mask::remember(&key);
        }
        request.model = None;
        return Ok(provider.decide(&request)?);
    }
    if let Some(_id) = model.strip_prefix("local:") {
        #[cfg(not(feature = "local-decisions"))]
        bail!("For a local model, build agentpool-mcp with --features local-decisions.");
        #[cfg(feature = "local-decisions")]
        {
            static LOCAL: std::sync::LazyLock<decision_models::Local> =
                std::sync::LazyLock::new(Default::default);
            request.model = Some(_id.to_owned());
            return Ok(LOCAL.decide(&request)?);
        }
    }
    let key = secrets::store().get(ACCOUNT).ok().flatten().filter(|key| !key.trim().is_empty())
        .or_else(|| std::env::var("OPENROUTER_API_KEY").ok().filter(|key| !key.trim().is_empty()))
        .with_context(||format!("Set the OpenRouter key in the system keyring under {}/{ACCOUNT} or set OPENROUTER_API_KEY for the server.", secrets::SERVICE))?;
    crate::mask::remember(&key);
    Ok(openrouter(key).decide(&request)?)
}

fn openrouter(key: String) -> OpenRouter {
    let mut provider = OpenRouter::new(key);
    // Only the isolated integration server can redirect OpenRouter.
    if std::env::var("AGENTPOOL_MCP_TEST_MEMORY_STORE").as_deref() == Ok("1")
        && let Ok(url) = std::env::var("AGENTPOOL_MCP_TEST_DECISIONS_URL")
    {
        provider = provider.base_url(url);
    }
    provider
}
