//! What models.dev and OpenRouter know about the models of the agents, which say little more than
//! a name.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agentpool_core::services::agent::default_cache_dir;
use model_scores::Scores;
use models_dev::{Catalog, Model, Status};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use crate::pick::Kind;

/// Nobody waits longer for what is only an extra.
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const RETRY_AFTER: Duration = Duration::from_secs(60);

/// Said once in an answer, where it shows such values. OpenRouter asks to name the sources.
const INDEXES: &str = "`scores` are indexes of Artificial Analysis (https://artificialanalysis.ai) via \
    OpenRouter: higher is better, small differences mean little.";
const ELO: &str = "`design_arena_elo` is from Design Arena (https://www.designarena.ai) via \
    OpenRouter, where people choose the better of two results: only comparable within a category.";
const SPEED: &str = "`faster_than_percent` of the models on OpenRouter, by tokens per second there: a \
    subscription can be faster or slower.";
/// The sources in short, for where the values stand by themselves.
const BY_INDEX: &str = "Indexes: Artificial Analysis (https://artificialanalysis.ai) via OpenRouter; \
    small differences mean little.";
const BY_ELO: &str = "Elo: Design Arena (https://www.designarena.ai) via OpenRouter.";
const BY_SPEED: &str = "Speed: percent of the models on OpenRouter that are slower there.";
const BY_PRICE: &str =
    "Price: mean of base input and output USD per million tokens from models.dev.";
const MORE: &str =
    "Some models have more scores: use a `search` that finds fewer models to see them.";

/// What is known, loaded when it is first needed.
#[derive(Default)]
pub struct Models {
    catalog: Extra<Catalog>,
    scores: Extra<Scores>,
}

impl Models {
    /// Each is `None` without a network, if it was never loaded before.
    pub async fn load(&self) -> (Option<Arc<Catalog>>, Option<Arc<Scores>>) {
        let catalog = models_dev::Client::new(folder()).with_timeout(TIMEOUT);
        tokio::join!(
            self.catalog
                .get(Catalog::is_outdated, move || catalog.load().ok()),
            self.scores(),
        )
    }

    /// The measure names need only the scores, even on a cold start.
    pub async fn scores(&self) -> Option<Arc<Scores>> {
        let scores = model_scores::Client::new(folder()).with_timeout(TIMEOUT);
        self.scores
            .get(Scores::is_outdated, move || scores.load().ok())
            .await
    }
}

/// When it was loaded, and what came.
struct Extra<T>(Mutex<Option<(Instant, Option<Arc<T>>)>>);

impl<T> Default for Extra<T> {
    fn default() -> Self {
        Self(Mutex::new(None))
    }
}

impl<T: Send + Sync + 'static> Extra<T> {
    async fn get(
        &self,
        is_outdated: fn(&T) -> bool,
        load: impl FnOnce() -> Option<T> + Send + 'static,
    ) -> Option<Arc<T>> {
        let mut loaded = self.0.lock().await;
        if let Some((when, extra)) = &*loaded {
            // An old copy is only good until there is a network again.
            let good_for = if extra.as_ref().is_some_and(|extra| !is_outdated(extra)) {
                MAX_AGE
            } else {
                RETRY_AFTER
            };
            if when.elapsed() < good_for {
                return extra.clone();
            }
        }
        let extra = tokio::task::spawn_blocking(load).await;
        let extra = extra.ok().flatten().map(Arc::new);
        *loaded = Some((Instant::now(), extra.clone()));
        extra
    }
}

/// Next to the agent registry's copy.
fn folder() -> PathBuf {
    default_cache_dir().with_file_name("models")
}

/// The model an agent offers as `value` and calls `name`.
pub fn find<'a>(catalog: &'a Catalog, value: &str, name: &str) -> Option<&'a Model> {
    let by_id = catalog.find(value);
    // Claude Code has `opus`, called "Opus 5.5".
    by_id.or_else(|| catalog.find_by_name(name))
}

/// The same model as OpenRouter lists it.
pub fn rated<'a>(scores: &'a Scores, value: &str, name: &str) -> Option<&'a model_scores::Model> {
    // One that is listed without scores has none, whatever its name is like.
    let by_id = scores.find(value);
    by_id.or_else(|| scores.find_by_name(name))
}

/// Where the values of a measure come from.
pub fn source(kind: &Kind) -> &'static str {
    match kind {
        Kind::Index => BY_INDEX,
        Kind::Elo { .. } => BY_ELO,
        Kind::Speed => BY_SPEED,
        Kind::Price => BY_PRICE,
    }
}

/// What the model an agent offers as `value` and calls `name` can do, and how fast it is: `all`
/// that is known, or what matters most. `notes` gets what has to be said about it.
pub fn abilities(
    scores: &Scores,
    (value, name): (&str, &str),
    all: bool,
    notes: &mut BTreeSet<&'static str>,
) -> Option<Map<String, Value>> {
    let model = rated(scores, value, name)?;
    let mut about = Map::new();
    let main = |index: &str| matches!(index, "coding_agent" | "intelligence");
    let indexes = model.indexes.iter();
    let shown = indexes.filter(|(index, _)| all || main(index));
    let shown: Map<_, _> = shown
        .map(|(index, score)| (index.clone(), number(*score)))
        .collect();
    if shown.len() < model.indexes.len() || !(all || model.elo.is_empty()) {
        notes.insert(MORE);
    }
    if !shown.is_empty() {
        notes.insert(INDEXES);
        about.insert("scores".into(), shown.into());
    }
    if all && !model.elo.is_empty() {
        notes.insert(ELO);
        let arenas = model.elo.iter().map(|(arena, categories)| {
            let elo = categories.iter();
            let elo: Map<_, _> = elo
                .map(|(category, elo)| (category.clone(), number(elo.round())))
                .collect();
            (arena.clone(), elo.into())
        });
        about.insert("design_arena_elo".into(), Value::Object(arenas.collect()));
    }
    if let Some(percent) = model.faster_than_percent {
        notes.insert(SPEED);
        about.insert("faster_than_percent".into(), percent.into());
    }
    Some(about)
}

/// `60` and not `60.0`.
pub fn number(number: f64) -> Value {
    if number.fract() == 0.0 {
        json!(number as i64)
    } else {
        json!(number)
    }
}

/// The kinds of content it takes.
pub fn accepts(model: &Model) -> Vec<String> {
    let kinds = model.modalities.input.iter();
    kinds.map(ToString::to_string).collect()
}

/// What helps to choose a model.
pub fn describe(model: &Model) -> Value {
    let mut about = json!({ "accepts": accepts(model) });
    if model.limit.context > 0 {
        about["context"] = json!(model.limit.context);
    }
    if let Some(cost) = &model.cost {
        let mut price = json!({ "input": cost.input, "output": cost.output });
        // Long prompts can cost more.
        let long = cost.tiers.iter().filter(|tier| tier.tier.kind == "context");
        let long: Vec<Value> = long
            .map(|t| json!({ "over_tokens": t.tier.size, "input": t.input, "output": t.output }))
            .collect();
        if !long.is_empty() {
            price["long_context"] = json!(long);
        }
        about["api_usd_per_mtok"] = price;
    }
    if let Some(knowledge) = &model.knowledge {
        about["knowledge"] = json!(knowledge);
    }
    if let Some(released) = &model.release_date {
        about["released"] = json!(released);
    }
    if let Some(status) = &model.status {
        about["status"] = json!(match status {
            Status::Alpha => "alpha",
            Status::Beta => "beta",
            Status::Deprecated => "deprecated",
            Status::Other(status) => status,
        });
    }
    about
}
