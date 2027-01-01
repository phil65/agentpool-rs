use super::*;

/// Judgment guidance can be text or structured JSON. A choice description
/// can also be null, in which case the option's name stands on its own.
#[skip_serializing_none]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Question {
    Noul(Binary),
    Predicate(Binary),
    Choice(Options),
    MultiChoice(Options),
    Score {
        instructions: Option<Value>,
        criteria: Vec<Value>,
    },
    Box {
        instructions: Value,
    },
    ExtractText(Extract),
    ExtractNumber(Extract<NumberSettings>),
    ExtractDate(Extract),
    ExtractTime(Extract),
    ExtractDatetime(Extract),
    ExtractDuration(Extract<NumberSettings>),
    MultiExtractText(Extract),
    MultiExtractNumber(Extract<NumberSettings>),
    MultiExtractDate(Extract),
    ExtractEstimate {
        instructions: Option<String>,
        criteria: EstimateSettings,
    },
    ExtractForecast {
        instructions: Option<String>,
        criteria: ForecastSettings,
    },
    #[serde(untagged)]
    Unknown(Unknown),
}

impl Question {
    pub fn noul(instructions: impl Into<Value>) -> Self {
        Self::Noul(Binary {
            instructions: Some(instructions.into()),
            criteria: None,
        })
    }

    pub fn choice<K: Into<String>, V: Into<Value>>(
        instructions: impl Into<Value>,
        options: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        Self::Choice(Options {
            instructions: Some(instructions.into()),
            criteria: options
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        })
    }

    pub fn score(
        instructions: impl Into<Value>,
        levels: impl IntoIterator<Item = impl Into<Value>>,
    ) -> Self {
        Self::Score {
            instructions: Some(instructions.into()),
            criteria: levels.into_iter().map(Into::into).collect(),
        }
    }
}

#[skip_serializing_none]
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Binary {
    pub instructions: Option<Value>,
    pub criteria: Option<BinaryCriteria>,
}

#[skip_serializing_none]
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BinaryCriteria {
    #[serde(rename = "true")]
    pub yes: Option<Value>,
    #[serde(rename = "false")]
    pub no: Option<Value>,
}

#[skip_serializing_none]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Options {
    pub instructions: Option<Value>,
    pub criteria: IndexMap<String, Value>,
}

#[skip_serializing_none]
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Extract<C = ValueSettings> {
    pub instructions: Option<String>,
    pub criteria: Option<C>,
}

#[skip_serializing_none]
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ValueSettings {
    pub unit: Option<String>,
    pub null_threshold: Option<f64>,
}

#[skip_serializing_none]
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NumberSettings {
    #[serde(flatten)]
    pub value: ValueSettings,
    pub integer: Option<bool>,
    pub decimals: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum NumberOrDate {
    Number(f64),
    Date(String),
}

#[skip_serializing_none]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EstimateSettings {
    #[serde(flatten)]
    pub value: ValueSettings,
    pub min: NumberOrDate,
    pub max: NumberOrDate,
    pub step: Option<Step>,
    pub scale: Option<Scale>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Step {
    Month,
    Year,
    #[serde(untagged)]
    Number(f64),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scale {
    Linear,
    Log,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ForecastSettings {
    #[serde(flatten)]
    pub range: EstimateSettings,
    pub horizon: u32,
    pub interval: Interval,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Interval {
    Step,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
}
