//! Choosing an agent and its model by what is known of them, instead of by name: plain data in, a
//! ranking out.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::num::NonZeroUsize;

use agentpool_core::services::agent::{
    PromptCapabilitiesInfo, QuotaMeterStatusUi, QuotaMeterUi, QuotaPoolStateUi, QuotaPoolUi,
};
use anyhow::{Result, bail};
use model_scores::Scores;
use rmcp::schemars;
use serde::Deserialize;

const QUOTA: &str = "quota";
const SPEED: &str = "speed";
const PRICE: &str = "price";

// The descriptions are in the schemas of both tools: every word costs the caller context.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(inline)]
pub struct Pick {
    /// Highest value wins. Use an index (`coding_agent`), Design Arena category (`website`),
    /// `speed` (percent of OpenRouter models that are slower) or `price` (mean base input and
    /// output USD per million tokens). Prefix with `-` for lowest, e.g. `-price` for cheapest.
    /// A wrong name gets you the list.
    pub best: String,
    /// Lower limits by the same names, and `quota`: the percent left of the agent's allowance,
    /// e.g. {"quota": 20, "intelligence": 50}. Where such a value is not known, the model is out.
    #[serde(default)]
    pub min: BTreeMap<String, f64>,
    /// Upper limits by measure, e.g. {"price": 5}. Only `min.quota` asks agents for quota.
    #[serde(default)]
    pub max: BTreeMap<String, f64>,
    /// Include every known measure in `values` and its source. The picked line stays short.
    #[serde(default)]
    pub all_values: bool,
    /// Makers whose models are out, as in OpenRouter's IDs, e.g. ["anthropic"]. For a second
    /// opinion name your own maker, as the best model may be the one you are.
    #[serde(default)]
    pub not_vendor: Vec<String>,
    /// Content the model has to take. For images and audio the agent has to take it too.
    #[serde(default)]
    pub accepts: Vec<Content>,
    /// Only these agents, by ID or name. Without it: all.
    #[serde(default)]
    pub agents: Vec<String>,
    /// All agents but these. Leave out remote agents (`remote` in `agent_info`) if the task needs
    /// the folder: they can't see files of this machine.
    #[serde(default)]
    pub not_agents: Vec<String>,
    /// Ask so many of the best models at once, each from another maker, and get all their answers
    /// in one result.
    pub count: Option<NonZeroUsize>,
    /// With `count`: take several models of one maker too.
    #[serde(default)]
    pub same_vendor: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
pub enum Content {
    Text,
    Image,
    Audio,
    Video,
    Pdf,
}

impl Content {
    fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Pdf => "pdf",
        }
    }
}

/// Something models are compared by.
#[derive(Debug, Clone, PartialEq)]
pub struct Measure {
    /// As it is shown.
    pub name: String,
    pub kind: Kind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Index,
    Elo { arena: String, category: String },
    Speed,
    Price,
}

impl Measure {
    fn of(&self, model: &Offered) -> Option<f64> {
        match &self.kind {
            Kind::Index => model.scores?.indexes.get(&self.name).copied(),
            Kind::Elo { arena, category } => model.scores?.elo.get(arena)?.get(category).copied(),
            Kind::Speed => model.scores?.faster_than_percent.map(f64::from),
            Kind::Price => model.price,
        }
    }
}

/// What a [`Pick`] asks of a model, with names that are known to exist.
#[derive(Debug)]
pub struct Criteria {
    best: Measure,
    lowest: bool,
    min: Vec<(Measure, f64)>,
    max: Vec<(Measure, f64)>,
    others: Option<Vec<Measure>>,
    min_quota: Option<f64>,
    /// In the form in which they are compared.
    not_vendor: Vec<String>,
    accepts: Vec<Content>,
}

impl Criteria {
    pub fn new(pick: &Pick, scores: &Scores) -> Result<Self> {
        let known = Known::new(scores);
        let wanted = pick.best.trim();
        let best = known.measure(wanted.strip_prefix('-').unwrap_or(wanted), "best")?;
        let mut min = Vec::new();
        let mut min_quota = None;
        for (name, limit) in &pick.min {
            if same(name, QUOTA) {
                min_quota = Some(*limit);
            } else {
                min.push((known.measure(name, "min")?, *limit));
            }
        }
        let mut max = Vec::new();
        for (name, limit) in &pick.max {
            max.push((known.measure(name, "max")?, *limit));
        }
        for vendor in &pick.not_vendor {
            if !known.vendors.iter().any(|known| same(known, vendor)) {
                let vendors: Vec<&str> = known.vendors.iter().copied().collect();
                bail!(
                    "`not_vendor`: there is no maker `{vendor}`. Known: {}",
                    vendors.join(", ")
                );
            }
        }
        let others = pick.all_values.then(|| {
            let mut others = known.measures();
            others.retain(|m| {
                m != &best && !min.iter().chain(&max).any(|(required, _)| required == m)
            });
            others
        });
        Ok(Self {
            best,
            lowest: wanted.starts_with('-'),
            min,
            max,
            others,
            min_quota,
            not_vendor: pick.not_vendor.iter().map(|v| comparable(v)).collect(),
            accepts: pick.accepts.clone(),
        })
    }

    pub fn needs_quota(&self) -> bool {
        self.min_quota.is_some()
    }
}

/// Canonical keys of the values a pick can return, independent of the configured agents.
pub fn measures(scores: &Scores) -> BTreeSet<String> {
    Known::new(scores)
        .measures()
        .into_iter()
        .map(|m| m.name)
        .collect()
}

/// The names that can be asked for.
struct Known<'a> {
    indexes: BTreeSet<&'a str>,
    /// The arenas of each category.
    categories: BTreeMap<&'a str, BTreeSet<&'a str>>,
    vendors: BTreeSet<&'a str>,
}

impl<'a> Known<'a> {
    fn new(scores: &'a Scores) -> Self {
        let mut known = Self {
            indexes: BTreeSet::new(),
            categories: BTreeMap::new(),
            vendors: BTreeSet::new(),
        };
        for model in scores.models() {
            let indexes = model.indexes.keys().map(String::as_str);
            known.indexes.extend(indexes);
            for (arena, categories) in &model.elo {
                for category in categories.keys() {
                    let arenas = known.categories.entry(category).or_default();
                    arenas.insert(arena);
                }
            }
            known.vendors.extend(vendor(&model.id));
        }
        known
    }

    fn category_names(&self, category: &str, arenas: &BTreeSet<&str>) -> Vec<String> {
        let taken = self.indexes.iter().any(|index| same(index, category))
            || [SPEED, PRICE, QUOTA, "faster_than_percent"]
                .iter()
                .any(|n| same(n, category));
        if arenas.len() == 1 && !taken {
            return vec![category.to_owned()];
        }
        arenas
            .iter()
            .map(|arena| format!("{arena}/{category}"))
            .collect()
    }

    fn measures(&self) -> Vec<Measure> {
        let mut all = vec![
            Measure {
                name: SPEED.into(),
                kind: Kind::Speed,
            },
            Measure {
                name: PRICE.into(),
                kind: Kind::Price,
            },
        ];
        for &name in &self.indexes {
            all.push(Measure {
                name: name.into(),
                kind: Kind::Index,
            });
        }
        for (&category, arenas) in &self.categories {
            let names = self.category_names(category, arenas);
            for (&arena, name) in arenas.iter().zip(names) {
                let kind = Kind::Elo {
                    arena: arena.into(),
                    category: category.into(),
                };
                all.push(Measure { name, kind });
            }
        }
        all
    }

    /// An index goes before a category of the same name. A category in several arenas has to be
    /// named with its arena: the values of two arenas can't be compared.
    fn measure(&self, wanted: &str, field: &str) -> Result<Measure> {
        let measure = |name: &str, kind| {
            let name = name.to_owned();
            Ok(Measure { name, kind })
        };
        // `agent_info` shows the speed as `faster_than_percent`.
        if same(wanted, SPEED) || same(wanted, "faster_than_percent") {
            return measure(SPEED, Kind::Speed);
        }
        if same(wanted, PRICE) {
            return measure(PRICE, Kind::Price);
        }
        if let Some(index) = self.indexes.iter().find(|index| same(index, wanted)) {
            return measure(index, Kind::Index);
        }
        let (arena, wanted_category) = match wanted.split_once('/') {
            Some((arena, category)) => (Some(arena), category),
            None => (None, wanted),
        };
        let mut categories = self.categories.iter();
        if let Some((category, arenas)) = categories.find(|(c, _)| same(c, wanted_category)) {
            let names = self.category_names(category, arenas);
            if arena.is_none() && arenas.len() > 1 {
                bail!(
                    "`{field}`: Design Arena has `{category}` in several arenas, say {}.",
                    names.join(" or ")
                );
            }
            for (&known, name) in arenas.iter().zip(names) {
                if arena.is_none_or(|arena| same(arena, known)) {
                    let kind = Kind::Elo {
                        arena: known.to_owned(),
                        category: (*category).to_owned(),
                    };
                    return measure(&name, kind);
                }
            }
        }
        let indexes: Vec<&str> = self.indexes.iter().copied().collect();
        let categories = self.categories.iter();
        let categories: Vec<String> = categories
            .flat_map(|(category, arenas)| self.category_names(category, arenas))
            .collect();
        bail!(
            "`{field}`: there is no `{wanted}`. Known: {SPEED}, {PRICE}{}; indexes: {}; categories of \
             Design Arena: {}",
            if field == "min" { ", quota" } else { "" },
            indexes.join(", "),
            categories.join(", ")
        )
    }
}

/// `Coding Agent` is `coding_agent`, and `xai` is `x-ai`.
fn comparable(name: &str) -> String {
    let letters = name.chars().filter(|c| c.is_alphanumeric());
    letters.flat_map(char::to_lowercase).collect()
}

fn same(a: &str, b: &str) -> bool {
    comparable(a) == comparable(b)
}

/// The maker of a model. `~maker/model-latest` is OpenRouter's name for a maker's newest one.
fn vendor(id: &str) -> Option<&str> {
    let (maker, _) = id.split_once('/')?;
    Some(maker.trim_start_matches('~'))
}

/// An agent that can be picked, with its models.
pub struct Candidate<'a> {
    pub agent: &'a str,
    /// It works on another machine.
    pub is_remote: bool,
    pub prompt: &'a PromptCapabilitiesInfo,
    pub quota: &'a [QuotaPoolUi],
    /// It is what the agent told before, not what it is now.
    pub quota_is_old: bool,
    pub models: Vec<Offered<'a>>,
}

/// A model as an agent offers it.
pub struct Offered<'a> {
    pub value: &'a str,
    pub name: &'a str,
    /// Whether the agent uses it if nobody asks for another.
    pub is_default: bool,
    pub scores: Option<&'a model_scores::Model>,
    /// A model can have a price at models.dev even if OpenRouter doesn't list it.
    pub catalog_id: Option<&'a str>,
    pub price: Option<f64>,
    /// The content it takes, if that is known.
    pub accepts: Option<Vec<String>>,
}

/// A model that meets the [`Criteria`].
#[derive(Debug, Clone, PartialEq)]
pub struct Match {
    pub agent: String,
    pub is_remote: bool,
    /// What the agent calls the model, and its name for people.
    pub model: String,
    pub name: String,
    pub vendor: String,
    /// The measures to report, starting with the one that decides the order.
    pub values: Vec<(Measure, f64)>,
    /// How many values counted and belong in the picked line.
    required: usize,
    /// Cached quota can break ties even when the caller did not ask for it.
    quota: Option<f64>,
    quota_requested: bool,
    all_values: bool,
    pub quota_is_old: bool,
    /// OpenRouter's ID without a variant such as `:free`.
    id: String,
}

impl Match {
    pub fn reported_quota(&self) -> Option<f64> {
        self.quota
            .filter(|_| self.quota_requested || self.all_values)
    }
}

/// In one line, with the values that counted.
impl fmt::Display for Match {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let remote = if self.is_remote { " (remote)" } else { "" };
        write!(f, "{}{remote} with the model {} (", self.agent, self.model)?;
        let values = &self.values[..self.required];
        for (index, (measure, value)) in values.iter().enumerate() {
            let comma = if index > 0 { ", " } else { "" };
            let name = &measure.name;
            write!(f, "{comma}{name} {}", rounded(name, *value))?;
        }
        if self.quota_requested
            && let Some(quota) = self.quota
        {
            write!(f, ", quota {} % left", quota.floor())?;
            if self.quota_is_old {
                f.write_str(" when it last told it")?;
            }
        }
        f.write_str(")")
    }
}

/// Why an agent is not in the ranking.
#[derive(Debug, Clone, PartialEq)]
pub enum Reason {
    Unavailable(String),
    NoModels,
    NoValue(String),
    Vendor,
    Content(&'static str),
    Below(String, f64),
    Above(String, f64),
    NoQuota,
    LowQuota(f64),
}

impl Reason {
    /// Whether it tells something about the agent's state, not only that it is not what the
    /// caller has asked for.
    pub fn is_news(&self) -> bool {
        matches!(
            self,
            Self::Unavailable(_) | Self::NoModels | Self::NoQuota | Self::LowQuota(_)
        )
    }

    /// How close a model came: the place in the order of the checks, then the value.
    fn progress(&self) -> (u8, f64) {
        match self {
            Self::Unavailable(_) | Self::NoModels => (0, 0.0),
            Self::Vendor => (1, 0.0),
            Self::Content(_) => (2, 0.0),
            Self::NoValue(_) => (3, 0.0),
            Self::Below(_, value) => (4, *value),
            Self::Above(_, value) => (4, -*value),
            Self::NoQuota => (5, -1.0),
            Self::LowQuota(left) => (5, *left),
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(error) => {
                write!(f, "not available: {}", short(error))
            }
            Self::NoModels => f.write_str("offers no choice of models"),
            Self::NoValue(name) => write!(f, "no {name} is known of its fitting models"),
            Self::Vendor => f.write_str("only has models of makers in `not_vendor`"),
            Self::Content(kind) => write!(f, "has no fitting model that takes {kind}"),
            Self::Below(name, value) => write!(f, "{name} is {} at most", rounded(name, *value)),
            Self::Above(name, value) => write!(f, "{name} is {} at least", rounded(name, *value)),
            Self::NoQuota => f.write_str("tells no quota"),
            Self::LowQuota(left) => write!(f, "{} % of its quota left", left.floor()),
        }
    }
}

/// The start of an error. More lines are the agent's log.
pub fn short(error: &str) -> String {
    let line = error.lines().next().unwrap_or_default();
    let short: String = line.chars().take(200).collect();
    let more = if short.len() < line.len() { "…" } else { "" };
    format!("{short}{more}")
}

/// Without the decimals that say nothing: an Elo is about 1200.
pub fn rounded(name: &str, value: f64) -> f64 {
    if name == PRICE {
        value
    } else if value.abs() >= 100.0 {
        value.round()
    } else {
        (value * 10.0).round() / 10.0
    }
}

/// The models that meet `criteria`, best first, and the agents without any.
///
/// Of equal ones, that of a local agent goes first, then that of the agent with more quota left
/// (one that tells none is last), then the order of the candidates counts. A model that an agent
/// offers under several values is there once: as the agent's default, or else as the first.
pub fn rank(criteria: &Criteria, candidates: &[Candidate]) -> (Vec<Match>, Vec<(String, Reason)>) {
    let mut found: Vec<Match> = Vec::new();
    let mut left_out = Vec::new();
    for candidate in candidates {
        let mut models: Vec<&Offered> = candidate.models.iter().collect();
        models.sort_by_key(|model| !model.is_default);
        let mut closest = Reason::NoModels;
        let before = found.len();
        for model in models {
            match check(criteria, candidate, model) {
                Ok(fitting) => found.push(fitting),
                Err(reason) if reason.progress() > closest.progress() => closest = reason,
                Err(_) => {}
            }
        }
        if found.len() == before {
            left_out.push((candidate.agent.to_owned(), closest));
        }
    }
    let descending = |a: f64, b: f64| b.partial_cmp(&a).unwrap_or(Ordering::Equal);
    let best = |found: &Match| found.values.first().map_or(f64::MIN, |(_, value)| *value);
    let quota = |found: &Match| found.quota.unwrap_or(-1.0);
    // Stable: what is equal stays in the order from above.
    found.sort_by(|a, b| {
        let order = descending(best(a), best(b));
        let order = if criteria.lowest {
            order.reverse()
        } else {
            order
        };
        order
            .then(a.is_remote.cmp(&b.is_remote))
            .then(descending(quota(a), quota(b)))
    });
    let mut seen = BTreeSet::new();
    found.retain(|found| seen.insert((found.agent.clone(), found.id.clone())));
    (found, left_out)
}

/// The best `count` of a ranking without the same model twice, and unless `same_vendor` without the
/// same maker twice.
pub fn best_of(ranking: &[Match], count: usize, same_vendor: bool) -> Vec<Match> {
    let mut seen = BTreeSet::new();
    let others = ranking.iter().filter(|found| {
        seen.insert(if same_vendor || found.vendor.is_empty() {
            &found.id
        } else {
            &found.vendor
        })
    });
    others.take(count).cloned().collect()
}

fn check(criteria: &Criteria, candidate: &Candidate, model: &Offered) -> Result<Match, Reason> {
    let no_value = |measure: &Measure| Reason::NoValue(measure.name.clone());
    let id = model
        .scores
        .map(|m| m.id.as_str())
        .or(model.catalog_id)
        .ok_or_else(|| no_value(&criteria.best))?;
    let vendor = vendor(id).unwrap_or_default();
    if !criteria.not_vendor.is_empty()
        && (vendor.is_empty() || criteria.not_vendor.contains(&comparable(vendor)))
    {
        return Err(Reason::Vendor);
    }
    for content in &criteria.accepts {
        let agent_takes = match content {
            Content::Image => candidate.prompt.image,
            Content::Audio => candidate.prompt.audio,
            // Every agent takes text. The others get to it as a link to the file.
            Content::Text | Content::Video | Content::Pdf => true,
        };
        let kind = content.name();
        let model_takes = match &model.accepts {
            Some(accepts) => accepts.iter().any(|accepted| accepted == kind),
            None => *content == Content::Text,
        };
        if !(agent_takes && model_takes) {
            return Err(Reason::Content(kind));
        }
    }
    let mut values = Vec::new();
    let mut require = |measure: &Measure| {
        let value = measure.of(model).ok_or_else(|| no_value(measure))?;
        if !values.iter().any(|(m, _)| m == measure) {
            values.push((measure.clone(), value));
        }
        Ok::<_, Reason>(value)
    };
    require(&criteria.best)?;
    for (measure, limit) in &criteria.min {
        let value = require(measure)?;
        if value < *limit {
            return Err(Reason::Below(measure.name.clone(), value));
        }
    }
    for (measure, limit) in &criteria.max {
        let value = require(measure)?;
        if value > *limit {
            return Err(Reason::Above(measure.name.clone(), value));
        }
    }
    let quota = if candidate.quota.is_empty() {
        None
    } else {
        quota_left(candidate, model)
    };
    if let Some(limit) = criteria.min_quota {
        let left = quota.ok_or(Reason::NoQuota)?;
        if left < limit {
            return Err(Reason::LowQuota(left));
        }
    }
    let required = values.len();
    if let Some(others) = &criteria.others {
        for measure in others {
            if let Some(value) = measure.of(model) {
                values.push((measure.clone(), value));
            }
        }
    }
    let id = id.split(':').next().unwrap_or_default();
    Ok(Match {
        agent: candidate.agent.to_owned(),
        is_remote: candidate.is_remote,
        model: model.value.to_owned(),
        name: model.name.to_owned(),
        vendor: vendor.to_owned(),
        values,
        required,
        quota,
        quota_requested: criteria.needs_quota(),
        all_values: criteria.others.is_some(),
        quota_is_old: quota.is_some() && candidate.quota_is_old,
        id: id.to_owned(),
    })
}

/// How many percent are left for `model`, one of the agent's: the lowest of the pools and windows
/// it counts against. `None`: the agent does not tell.
fn quota_left(candidate: &Candidate, model: &Offered) -> Option<f64> {
    let agent = words(candidate.agent);
    let is_for = |pool: &QuotaPoolUi, model: &Offered| is_named_after(pool, model, &agent);
    let counts = |pool: &&QuotaPoolUi| {
        if let Some(listed) = listed_models(pool) {
            return listed
                .iter()
                .any(|listed| listed.is_subset(&words_of(model)));
        }
        let mut all = candidate.models.iter();
        is_for(pool, model) || !all.any(|other| is_for(pool, other))
    };
    let lowest = |extra: bool| {
        let pools = candidate
            .quota
            .iter()
            .filter(|pool| is_extra(pool) == extra);
        pools.filter(counts).filter_map(pool_left).reduce(f64::min)
    };
    // Credits are for when the plan is used up: without any, the plan still works.
    lowest(false).or_else(|| lowest(true))
}

fn pool_left(pool: &QuotaPoolUi) -> Option<f64> {
    match pool.state {
        Some(QuotaPoolStateUi::Exhausted) => Some(0.0),
        // One without meters is just not set up.
        Some(QuotaPoolStateUi::Unavailable) => (!pool.meters.is_empty()).then_some(0.0),
        Some(QuotaPoolStateUi::Available) | None => {
            pool.meters.iter().filter_map(meter_left).reduce(f64::min)
        }
    }
}

fn meter_left(meter: &QuotaMeterUi) -> Option<f64> {
    if meter.status == Some(QuotaMeterStatusUi::Exceeded) {
        return Some(0.0);
    }
    let of_limit = || {
        let limit = meter.limit.filter(|limit| *limit > 0.0)?;
        let left = meter.remaining.or_else(|| Some(limit - meter.used?))?;
        Some(left / limit * 100.0)
    };
    let left = meter.used_percent.map(|used| 100.0 - used);
    let left = left.or_else(of_limit).filter(|left| left.is_finite())?;
    Some(left.clamp(0.0, 100.0))
}

/// Whether a pool is credits or a budget beside the plan. ACP has no field for it, so it goes by
/// the unit and the name: Codex has `credits`, Claude Code `extra_usage`.
fn is_extra(pool: &QuotaPoolUi) -> bool {
    let is_money = |unit: &str| {
        unit == "credits" || (unit.len() == 3 && unit.chars().all(|c| c.is_ascii_uppercase()))
    };
    let mut units = pool.meters.iter().filter_map(|meter| meter.unit.as_deref());
    let mut names = words(&pool.id);
    names.extend(words(pool.label.as_deref().unwrap_or_default()));
    let is_named = |word: &&str| names.contains(*word);
    units.any(is_money) || ["extra", "credit", "credits"].iter().any(is_named)
}

/// Whether a pool is for this model: it has the model's ID (Codex), or a label like "Opus weekly"
/// (Claude Code). The pool of a whole plan names none, or only the agent, like "Codex usage".
fn is_named_after(pool: &QuotaPoolUi, model: &Offered, agent: &BTreeSet<String>) -> bool {
    const NO_MODEL: [&str; 7] = [
        "hourly", "daily", "weekly", "monthly", "limit", "usage", "quota",
    ];
    // Without a provider before it, as in `openai/gpt-6.3-spark`.
    let model_id = model.value.rsplit('/').next().unwrap_or_default();
    if same(&pool.id, model.value) || same(&pool.id, model_id) {
        return true;
    }
    let mut label = words(pool.label.as_deref().unwrap_or_default());
    label.retain(|word| !NO_MODEL.contains(&word.as_str()));
    let of_model = words_of(model);
    let has_name = label.iter().any(|word| word.contains(char::is_alphabetic));
    has_name && !label.contains("plan") && !label.is_subset(agent) && label.is_subset(&of_model)
}

/// The words of each model that a pool names as its own, as Antigravity's do: "Models within this
/// group: Gemini Neon, Gemini Carbon". Such a pool is for no other model, also if the agent offers
/// none of them.
fn listed_models(pool: &QuotaPoolUi) -> Option<Vec<BTreeSet<String>>> {
    let listed = pool.description.as_deref()?;
    let listed = listed.strip_prefix("Models within this group:")?;
    let listed = listed.split(',').map(words);
    Some(listed.filter(|words| !words.is_empty()).collect())
}

fn words_of(model: &Offered) -> BTreeSet<String> {
    let mut words = words(model.value);
    words.extend(self::words(model.name));
    words
}

fn words(text: &str) -> BTreeSet<String> {
    let words = text.split(|c: char| !c.is_alphanumeric());
    let words = words.filter(|word| !word.is_empty());
    words.map(str::to_lowercase).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// As OpenRouter lists them. A category `3d` is in both arenas, `svg` in one.
    fn scores() -> Scores {
        let model = |id: &str, coding: Option<f64>, legal: f64, elo: f64| {
            json!({
                "id": id, "name": id, "benchmarks": {
                    "artificial_analysis": { "coding_agent_index": coding, "legal_index": legal },
                    "design_arena": [
                        { "arena": "models", "category": "3d", "elo": elo },
                        { "arena": "agents", "category": "3d", "elo": 2000.0 - elo },
                        { "arena": "models", "category": "svg", "elo": elo },
                    ],
                },
            })
        };
        let list = json!({ "data": [
            model("anthropic/opus-5.6", Some(60.0), 50.0, 1100.0),
            model("anthropic/opus-5.6:free", Some(60.0), 50.0, 1100.0),
            model("anthropic/sonnet-5.6", Some(57.0), 40.0, 1300.0),
            model("openai/gpt-6.3", Some(55.0), 70.0, 1200.0),
            model("openai/gpt-6.3-spark", Some(40.0), 30.0, 900.0),
            model("x-ai/grok-9", None, 80.0, 1000.0),
        ] });
        Scores::from_json(list.to_string().as_bytes()).unwrap()
    }

    fn pick(pick: serde_json::Value) -> Pick {
        serde_json::from_value(pick).unwrap()
    }

    fn meter(used_percent: f64) -> QuotaMeterUi {
        QuotaMeterUi {
            id: "window".into(),
            label: None,
            used_percent: Some(used_percent),
            used: None,
            limit: None,
            remaining: None,
            unit: None,
            window: None,
            resets_at: None,
            status: None,
        }
    }

    fn pool(id: &str, label: Option<&str>, meters: Vec<QuotaMeterUi>) -> QuotaPoolUi {
        QuotaPoolUi {
            id: id.into(),
            label: label.map(str::to_owned),
            description: None,
            state: None,
            meters,
        }
    }

    const TEXT_ONLY: PromptCapabilitiesInfo = PromptCapabilitiesInfo {
        image: false,
        audio: false,
        embedded_context: false,
        skill: false,
    };

    fn agent<'a>(
        scores: &'a Scores,
        agent: &'a str,
        quota: &'a [QuotaPoolUi],
        models: &[&'a str],
    ) -> Candidate<'a> {
        let offered = models.iter().map(|model| Offered {
            value: model,
            name: model,
            is_default: false,
            scores: scores.find(model),
            catalog_id: None,
            price: None,
            accepts: Some(vec!["text".into(), "image".into(), "pdf".into()]),
        });
        Candidate {
            agent,
            is_remote: false,
            prompt: &TEXT_ONLY,
            quota,
            quota_is_old: false,
            models: offered.collect(),
        }
    }

    /// The agents and models in their order, and why others are not there.
    fn ranked(wanted: serde_json::Value, candidates: &[Candidate]) -> (Vec<String>, Vec<String>) {
        let criteria = Criteria::new(&pick(wanted), &scores()).unwrap();
        let (found, left_out) = rank(&criteria, candidates);
        let found = found.iter().map(|m| format!("{} {}", m.agent, m.model));
        let left_out = left_out
            .iter()
            .map(|(agent, why)| format!("{agent}: {why}"));
        (found.collect(), left_out.collect())
    }

    #[test]
    fn the_highest_value_wins_within_the_limits() {
        let scores = scores();
        let all = [
            agent(&scores, "claude", &[], &["sonnet-5.6", "opus-5.6"]),
            agent(
                &scores,
                "codex",
                &[],
                &["gpt-6.3", "gpt-6.3-spark", "unknown"],
            ),
            agent(&scores, "grok", &[], &["grok-9"]),
        ];
        let (found, left_out) = ranked(json!({ "best": "coding_agent" }), &all);
        let coding = [
            "claude opus-5.6",
            "claude sonnet-5.6",
            "codex gpt-6.3",
            "codex gpt-6.3-spark",
        ];
        assert_eq!(found, coding);
        assert_eq!(
            left_out,
            ["grok: no coding_agent is known of its fitting models"]
        );

        let limits = json!({ "best": "Legal", "min": { "coding_agent": 50, "svg": 1200 } });
        let (found, left_out) = ranked(limits, &all);
        assert_eq!(found, ["codex gpt-6.3", "claude sonnet-5.6"]);
        assert_eq!(left_out.len(), 1);

        let limits = json!({ "best": "legal", "min": { "coding_agent": 58.5 } });
        assert_eq!(
            ranked(limits, &all).1[0],
            "codex: coding_agent is 55 at most"
        );

        let others = json!({ "best": "legal", "not_vendor": ["Anthropic", "xai"] });
        let (found, left_out) = ranked(others, &all);
        assert_eq!(found, ["codex gpt-6.3", "codex gpt-6.3-spark"]);
        assert_eq!(left_out.len(), 2);

        // The reason is that of the model that came closest.
        let mixed = [agent(&scores, "mixed", &[], &["opus-5.6", "grok-9"])];
        let others = json!({ "best": "coding_agent", "not_vendor": ["anthropic"] });
        let reason = "mixed: no coding_agent is known of its fitting models";
        assert_eq!(ranked(others, &mixed).1, [reason]);
    }

    #[test]
    fn cheapest_with_a_floor_and_best_with_a_ceiling() {
        let scores = scores();
        let mut candidate = agent(
            &scores,
            "a",
            &[],
            &[
                "opus-5.6",
                "sonnet-5.6",
                "gpt-6.3",
                "gpt-6.3-spark",
                "unlisted",
            ],
        );
        for (offered, price) in
            candidate
                .models
                .iter_mut()
                .zip([Some(8.0), Some(0.025), None, Some(0.0), Some(0.01)])
        {
            offered.price = price;
        }
        candidate.models[4].catalog_id = Some("maker/unlisted");
        let all = [candidate];
        let cheap = json!({ "best": "-price", "min": { "coding_agent": 50 } });
        assert_eq!(ranked(cheap, &all).0, ["a sonnet-5.6", "a opus-5.6"]);
        let cap = json!({ "best": "coding_agent", "max": { "price": 0.025 } });
        assert_eq!(ranked(cap, &all).0, ["a sonnet-5.6", "a gpt-6.3-spark"]);
        let cap = json!({ "best": "-price", "max": { "price": 0.01 } });
        assert_eq!(ranked(cap, &all).0, ["a gpt-6.3-spark", "a unlisted"]);
        let wanted =
            pick(json!({ "best": "price", "min": { "price": 0.025 }, "max": { "price": 0.025 } }));
        let (found, _) = rank(&Criteria::new(&wanted, &scores).unwrap(), &all);
        assert_eq!(
            found[0].to_string(),
            "a with the model sonnet-5.6 (price 0.025)"
        );
    }

    #[test]
    fn discovered_names_are_unambiguous_keys_for_the_whole_model() {
        let scores = scores();
        let all = [agent(&scores, "a", &[], &["opus-5.6"])];
        let names = measures(&scores);
        let keys = names.iter().map(String::as_str).collect::<Vec<_>>();
        assert_eq!(
            keys,
            [
                "agents/3d",
                "coding_agent",
                "legal",
                "models/3d",
                "price",
                "speed",
                "svg"
            ]
        );
        for name in &names {
            let wanted = pick(json!({ "best": name }));
            let criteria = Criteria::new(&wanted, &scores).unwrap();
            assert_eq!(&criteria.best.name, name);
        }
        let wanted = pick(json!({ "best": "models/svg", "all_values": true }));
        let (found, _) = rank(&Criteria::new(&wanted, &scores).unwrap(), &all);
        let values = found[0]
            .values
            .iter()
            .map(|(m, v)| (m.name.as_str(), *v))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(
            values,
            BTreeMap::from([
                ("agents/3d", 900.0),
                ("coding_agent", 60.0),
                ("legal", 50.0),
                ("models/3d", 1100.0),
                ("svg", 1100.0),
            ])
        );
    }

    #[test]
    fn several_are_of_different_makers_if_not_wanted_otherwise() {
        let scores = scores();
        let all = [
            agent(&scores, "claude", &[], &["sonnet-5.6", "opus-5.6"]),
            agent(&scores, "many", &[], &["opus-5.6", "gpt-6.3"]),
        ];
        let criteria = Criteria::new(&pick(json!({ "best": "coding_agent" })), &scores).unwrap();
        let (ranking, _) = rank(&criteria, &all);
        let best = |count: usize, same_vendor: bool| {
            let best = best_of(&ranking, count, same_vendor);
            let best = best.iter().map(|m| format!("{} {}", m.agent, m.model));
            best.collect::<Vec<_>>()
        };
        assert_eq!(best(1, false), ["claude opus-5.6"]);
        assert_eq!(best(3, false), ["claude opus-5.6", "many gpt-6.3"]);
        assert_eq!(best(2, true), ["claude opus-5.6", "claude sonnet-5.6"]);
        // Nobody is asked twice for the same model.
        assert_eq!(best(9, true).len(), 3);
    }

    #[test]
    fn names_have_to_exist_and_be_clear() {
        let scores = scores();
        let name = |name: &str| {
            let criteria = Criteria::new(&pick(json!({ "best": name })), &scores);
            criteria
                .map(|c| c.best.name)
                .map_err(|error| error.to_string())
        };
        assert_eq!(name("Coding Agent").unwrap(), "coding_agent");
        assert_eq!(name("SVG").unwrap(), "svg");
        assert_eq!(name("models/svg").unwrap(), "svg");
        assert_eq!(name("agents/3D").unwrap(), "agents/3d");
        assert_eq!(name("faster_than_percent").unwrap(), "speed");
        assert!(
            name("3d")
                .unwrap_err()
                .contains("say agents/3d or models/3d")
        );
        let unknown = name("agents/svg").unwrap_err();
        assert!(unknown.contains("legal; categories") && unknown.contains("models/3d, svg"));
        assert!(!unknown.contains("quota") && name("quota").is_err());

        // In the arena asked for, not in the other one.
        let models = [agent(
            &scores,
            "all",
            &[],
            &["gpt-6.3", "sonnet-5.6", "opus-5.6"],
        )];
        let (found, _) = ranked(json!({ "best": "models/3d" }), &models);
        assert_eq!(found[0], "all sonnet-5.6");
        let (found, _) = ranked(json!({ "best": "agents/3d" }), &models);
        assert_eq!(found[0], "all opus-5.6");
    }

    #[test]
    fn a_pool_that_lists_its_models_counts_for_no_other() {
        let scores = scores();
        let listing = |id: &str, models: &str, used: f64| QuotaPoolUi {
            description: Some(format!("Models within this group: {models}")),
            ..pool(id, Some(id), vec![meter(used)])
        };
        // The agent offers no model of the second, and one of the first in a variant.
        let quota = [
            listing("ours", "GPT 6.3, Sonnet 5.6", 30.0),
            listing("theirs", "Grok 9", 100.0),
        ];
        let models = [
            "openai/gpt-6.3",
            "anthropic/sonnet-5.6",
            "anthropic/opus-5.6",
        ];
        let agents = [agent(&scores, "agy", &quota, &models)];
        let wanted = json!({ "best": "coding_agent", "min": { "quota": 60 } });
        let (found, _) = ranked(wanted, &agents);
        assert_eq!(found, ["agy anthropic/sonnet-5.6", "agy openai/gpt-6.3"]);
    }

    #[test]
    fn equal_models_go_by_place_quota_and_order() {
        let scores = scores();
        let (much, little) = (
            [pool("plan", None, vec![meter(10.0)])],
            [pool("plan", None, vec![meter(90.0)])],
        );
        let mut all = [
            agent(&scores, "remote", &much, &["opus-5.6"]),
            agent(&scores, "silent", &[], &["opus-5.6"]),
            agent(&scores, "little", &little, &["opus-5.6"]),
            agent(&scores, "much", &much, &["opus-5.6"]),
            agent(&scores, "much too", &much, &["opus-5.6"]),
        ];
        all[0].is_remote = true;
        let order =
            ["much", "much too", "little", "silent", "remote"].map(|a| format!("{a} opus-5.6"));
        assert_eq!(ranked(json!({ "best": "legal" }), &all).0, order);
    }

    #[test]
    fn a_model_with_several_values_is_there_once() {
        let scores = scores();
        let values = [
            "sonnet-5.6",
            "opus-5.6:free",
            "opus-5.6",
            "anthropic/opus-5.6",
        ];
        let mut all = [agent(&scores, "a", &[], &values)];
        let wanted = json!({ "best": "coding_agent" });
        assert_eq!(
            ranked(wanted.clone(), &all).0,
            ["a opus-5.6:free", "a sonnet-5.6"]
        );
        all[0].models[3].is_default = true;
        assert_eq!(
            ranked(wanted, &all).0,
            ["a anthropic/opus-5.6", "a sonnet-5.6"]
        );
    }

    #[test]
    fn content_is_a_matter_of_the_model_and_where_needed_the_agent() {
        let scores = scores();
        let mut all = [
            agent(&scores, "a", &[], &["gpt-6.3"]),
            agent(&scores, "b", &[], &["gpt-6.3"]),
        ];
        let images = PromptCapabilitiesInfo {
            image: true,
            ..TEXT_ONLY
        };
        all[1].prompt = &images;
        let found = |kinds: &[&str]| ranked(json!({ "best": "legal", "accepts": kinds }), &all).0;
        assert_eq!(found(&["text", "pdf"]).len(), 2);
        assert_eq!(found(&["image"]), ["b gpt-6.3"]);
        assert!(found(&["video"]).is_empty());
        all[1].models[0].accepts = None;
        let (found, left_out) = ranked(json!({ "best": "legal", "accepts": ["image"] }), &all);
        assert!(found.is_empty());
        assert_eq!(left_out[1], "b: has no fitting model that takes image");
    }

    #[test]
    fn the_lowest_quota_counts() {
        let scores = scores();
        let models = ["opus-5.6", "gpt-6.3", "gpt-6.3-spark"];
        let left = |pools: &[QuotaPoolUi]| {
            let agent = agent(&scores, "a", pools, &models);
            [0, 1, 2].map(|model| quota_left(&agent, &agent.models[model]))
        };
        let plan = pool("codex", None, vec![meter(20.0), meter(36.0)]);
        assert_eq!(left(&[]), [None; 3]);
        assert_eq!(left(std::slice::from_ref(&plan)), [Some(64.0); 3]);

        // Codex without credits, and Claude Code with its budget used up.
        let mut credits = pool(
            "credits",
            Some("Credits"),
            vec![QuotaMeterUi {
                used_percent: None,
                remaining: Some(0.0),
                unit: Some("credits".into()),
                ..meter(0.0)
            }],
        );
        assert_eq!(left(std::slice::from_ref(&credits)), [None; 3]);
        credits.state = Some(QuotaPoolStateUi::Exhausted);
        let extra = pool("extra_usage", Some("Extra usage"), vec![meter(100.0)]);
        assert_eq!(
            left(&[plan.clone(), credits.clone(), extra]),
            [Some(64.0); 3]
        );
        assert_eq!(left(&[credits]), [Some(0.0); 3]);

        // Only for some models, by label or ID.
        let opus = pool("seven_day_opus", Some("Opus weekly"), vec![meter(95.0)]);
        let spark = pool("gpt-6.3-spark", None, vec![meter(70.0)]);
        let named = left(&[plan.clone(), opus, spark]);
        assert_eq!(named, [Some(5.0), Some(64.0), Some(30.0)]);

        // Under another value of the same model too, but not by the name of the agent.
        let pools = [
            pool("plan", Some("GPT usage"), vec![meter(60.0)]),
            pool("gpt-6.3-spark", None, vec![meter(70.0)]),
        ];
        let gpt = agent(
            &scores,
            "gpt",
            &pools,
            &["opus-5.6", "openai/gpt-6.3-spark"],
        );
        let of_gpt = [0, 1].map(|model| quota_left(&gpt, &gpt.models[model]));
        assert_eq!(of_gpt, [Some(40.0), Some(30.0)]);

        let mut used_up = plan.clone();
        used_up.state = Some(QuotaPoolStateUi::Exhausted);
        assert_eq!(left(&[used_up]), [Some(0.0); 3]);
        let mut off = pool("other", None, vec![]);
        off.state = Some(QuotaPoolStateUi::Unavailable);
        assert_eq!(left(&[plan, off]), [Some(64.0); 3]);
        let count = |remaining, used| QuotaMeterUi {
            used_percent: None,
            remaining,
            used,
            limit: Some(200.0),
            ..meter(0.0)
        };
        assert_eq!(meter_left(&count(Some(50.0), None)), Some(25.0));
        assert_eq!(meter_left(&count(None, Some(250.0))), Some(0.0));
        assert_eq!(meter_left(&count(None, None)), None);
    }

    #[test]
    fn a_limit_for_the_quota_needs_an_agent_that_tells_it() {
        let scores = scores();
        let half = [pool("plan", None, vec![meter(50.0)])];
        let all = [
            agent(&scores, "a", &[], &["opus-5.6"]),
            agent(&scores, "b", &half, &["gpt-6.3"]),
        ];
        let limit = |left: i32| ranked(json!({ "best": "legal", "min": { "quota": left } }), &all);
        let (found, left_out) = limit(50);
        assert_eq!(
            (found, left_out),
            (vec!["b gpt-6.3".into()], vec!["a: tells no quota".into()])
        );
        assert_eq!(limit(51).1[1], "b: 50 % of its quota left");
    }
}
