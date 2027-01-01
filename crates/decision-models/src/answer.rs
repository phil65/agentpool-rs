use super::*;

pub type Probabilities = IndexMap<String, f64>;

/// Match the variant before acting. Unknown or missing answers are unanswered.
#[skip_serializing_none]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Answer {
    Noul {
        noul: f64,
        confidence: Option<f64>,
        #[serde(flatten)]
        extra: Fields,
    },
    Choice {
        choice: String,
        probabilities: Option<Probabilities>,
        confidence: Option<f64>,
        #[serde(flatten)]
        extra: Fields,
    },
    MultiChoice {
        choices: Vec<String>,
        probabilities: Option<Probabilities>,
        confidence: Option<f64>,
        #[serde(flatten)]
        extra: Fields,
    },
    Score {
        score: f64,
        probabilities: Option<Probabilities>,
        legend: Option<Fields>,
        confidence: Option<f64>,
        #[serde(flatten)]
        extra: Fields,
    },
    Box {
        #[serde(rename = "box")]
        region: Region,
        confidence: Option<f64>,
        #[serde(flatten)]
        extra: Fields,
    },
    Refusal {
        #[serde(flatten)]
        extra: Fields,
    },
    ExtractText(Extraction<String>),
    ExtractNumber(Extraction<f64>),
    ExtractDate(Extraction<String>),
    ExtractTime(Extraction<String>),
    ExtractDatetime(Extraction<String>),
    ExtractDuration(Extraction<f64>),
    MultiExtractText(ListExtraction<String>),
    MultiExtractNumber(ListExtraction<f64>),
    MultiExtractDate(ListExtraction<String>),
    ExtractEstimate(Distribution),
    ExtractForecast(Forecast),
    #[serde(untagged)]
    Unknown(Unknown),
}

/// Fractions of the image dimensions, measured from the top left.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Region {
    pub top: f64,
    pub bottom: f64,
    pub left: f64,
    pub right: f64,
}

#[skip_serializing_none]
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    pub confidence: Option<f64>,
    pub p_null: Option<f64>,
    pub source: Option<String>,
    pub spell_confidence: Option<f64>,
    #[serde(flatten)]
    pub extra: Fields,
}

#[skip_serializing_none]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Extraction<T> {
    /// Explicit null means the value wasn't found. A missing field is malformed.
    #[serialize_always]
    #[serde(deserialize_with = "Option::deserialize")]
    pub value: Option<T>,
    pub guess: Option<T>,
    pub span: Option<[usize; 2]>,
    pub unit: Option<String>,
    #[serde(flatten)]
    pub evidence: Evidence,
}

#[skip_serializing_none]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ListExtraction<T> {
    #[serialize_always]
    #[serde(deserialize_with = "Option::deserialize")]
    pub value: Option<Vec<T>>,
    pub guess: Option<Vec<T>>,
    pub spans: Option<Vec<Option<[usize; 2]>>>,
    pub confidences: Option<Vec<f64>>,
    #[serde(flatten)]
    pub evidence: Evidence,
}

#[skip_serializing_none]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Distribution {
    #[serialize_always]
    #[serde(deserialize_with = "Option::deserialize")]
    pub value: Option<NumberOrDate>,
    pub guess: Option<NumberOrDate>,
    pub mean: Option<NumberOrDate>,
    pub median: Option<NumberOrDate>,
    pub p10: Option<NumberOrDate>,
    pub p90: Option<NumberOrDate>,
    pub p_below: Option<f64>,
    pub p_above: Option<f64>,
    pub quantiles: Option<Vec<NumberOrDate>>,
    #[serde(flatten)]
    pub evidence: Evidence,
}

#[skip_serializing_none]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Forecast {
    #[serialize_always]
    #[serde(deserialize_with = "Option::deserialize")]
    pub value: Option<Vec<NumberOrDate>>,
    pub guess: Option<Vec<NumberOrDate>>,
    pub mean: Option<Vec<NumberOrDate>>,
    pub median: Option<Vec<NumberOrDate>>,
    pub p10: Option<Vec<NumberOrDate>>,
    pub p90: Option<Vec<NumberOrDate>>,
    pub steps: Option<Vec<Distribution>>,
    #[serde(flatten)]
    pub evidence: Evidence,
}
