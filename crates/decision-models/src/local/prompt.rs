//! D1 prompt formats and option readout, following acp-web's local-decisions-prompt.ts.
use regex::Regex;
use serde_json::Value;
use std::{collections::HashSet, sync::LazyLock};

use super::{Model, failure};
use crate::{Answer, Error, Fields, Question, Questions};

pub(super) trait Encode {
    fn ids(&self, text: &str) -> Result<Vec<i64>, Error>;
}

impl Encode for tokenizers::Tokenizer {
    fn ids(&self, text: &str) -> Result<Vec<i64>, Error> {
        let tokens = self.encode(text, false).map_err(failure)?;
        Ok(tokens.get_ids().iter().map(|&id| id.into()).collect())
    }
}

fn dumps(v: &Value) -> String {
    match v {
        Value::Array(a) => format!("[{}]", a.iter().map(dumps).collect::<Vec<_>>().join(", ")),
        Value::Object(o) => format!(
            "{{{}}}",
            o.iter()
                .map(|(k, v)| format!("{}: {}", Value::String(k.clone()), dumps(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        _ => v.to_string(),
    }
}

fn text(v: &Value) -> String {
    v.as_str().map_or_else(|| dumps(v), str::to_owned)
}

fn escape(s: &str) -> String {
    static SPECIAL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"<\|([A-Za-z0-9_]+)\|>").unwrap());
    SPECIAL.replace_all(s, "<¦$1¦>").into_owned()
}

fn chat_text(s: &str) -> String {
    escape(s).replace("<image>", "<¦image¦>")
}

#[derive(PartialEq, Debug, Clone, Copy)]
pub(super) enum Kind {
    Choice,
    Score,
    Noul,
}

pub(super) struct Prompt {
    pub name: String,
    pub kind: Kind,
    instructions: String,
    // Option key and its description, in request order. Omni expects false first.
    options: Vec<(String, String)>,
}

pub(super) fn normalize(questions: &Questions, model: Model) -> Result<Vec<Prompt>, Error> {
    if questions.is_empty() {
        return Err(Error::InvalidRequest(
            "expected at least one question".into(),
        ));
    }
    questions
        .iter()
        .map(|(name, q)| {
            let (kind, instructions, options) = match q {
                Question::Noul(q) | Question::Predicate(q) => {
                    let c = q.criteria.as_ref();
                    let guidance = |v: Option<&Value>| {
                        v.filter(|v| !v.is_null()).map(text).unwrap_or_default()
                    };
                    (
                        Kind::Noul,
                        &q.instructions,
                        vec![
                            ("false".into(), guidance(c.and_then(|c| c.no.as_ref()))),
                            ("true".into(), guidance(c.and_then(|c| c.yes.as_ref()))),
                        ],
                    )
                }
                Question::Choice(q) => (
                    Kind::Choice,
                    &q.instructions,
                    q.criteria
                        .iter()
                        .map(|(k, v)| {
                            (k.clone(), if v.is_null() { String::new() } else { text(v) })
                        })
                        .collect(),
                ),
                Question::Score {
                    instructions,
                    criteria,
                } => {
                    if model == Model::Three && criteria.len() > 10 {
                        return Err(Error::InvalidRequest(format!(
                            "{name}: d1-3b accepts at most 10 levels"
                        )));
                    }
                    (
                        Kind::Score,
                        instructions,
                        criteria
                            .iter()
                            .enumerate()
                            .map(|(i, v)| (i.to_string(), text(v)))
                            .collect(),
                    )
                }
                _ => {
                    return Err(Error::Unsupported {
                        name: name.clone(),
                        accepted_question_types: &["noul", "predicate", "choice", "score"],
                    });
                }
            };
            if options.len() < 2 {
                return Err(Error::InvalidRequest(format!(
                    "{name}: at least two options required"
                )));
            }
            Ok(Prompt {
                name: name.clone(),
                kind,
                instructions: instructions.as_ref().map(text).unwrap_or_default(),
                options,
            })
        })
        .collect()
}

pub(super) struct Row {
    pub ids: Vec<i64>,
    pub markers: Vec<i64>,
    pub truncated: bool,
}

impl Prompt {
    pub fn option_count(&self) -> usize {
        self.options.len()
    }

    pub fn temperature(&self, temps: &Value) -> f64 {
        let kind = match self.kind {
            Kind::Noul => "noul",
            Kind::Choice => "choice",
            Kind::Score => "score",
        };
        let size = match self.options.len() {
            2 => "2",
            3..=5 => "3-5",
            6..=10 => "6-10",
            _ => "11+",
        };
        temps[format!("{kind}:{size}")]
            .as_f64()
            .or_else(|| temps[kind].as_f64())
            .unwrap_or(1.0)
    }

    pub fn omni(
        &self,
        tok: &impl Encode,
        state: Option<&Value>,
        max: usize,
        image: bool,
    ) -> Result<Row, Error> {
        let id = |s: &str| match tok.ids(s)?.as_slice() {
            [id] => Ok(*id),
            _ => Err(failure(format!("expected a single token for {s}"))),
        };
        let count = self.options.len();
        let budget = (count * 24 + 32).min(max / 2).max(96);
        let per = (budget.saturating_sub(3 * count) / count).max(2);
        let mut question = vec![id("<|reserved_8|>")?];
        question.extend(
            tok.ids(&escape(&self.instructions))?
                .into_iter()
                .take(budget - 1),
        );
        let mut markers = Vec::new();
        for (i, (key, desc)) in self.options.iter().enumerate() {
            let option = match self.kind {
                Kind::Choice if desc.is_empty() => key.clone(),
                Kind::Choice => format!("{key}: {desc}"),
                Kind::Score => format!("level {i}: {desc}"),
                Kind::Noul => {
                    let defaults = if image && self.options.iter().all(|(_, d)| d.is_empty()) {
                        ["no", "yes"]
                    } else {
                        [
                            "no, the statement does not hold",
                            "yes, the statement holds",
                        ]
                    };
                    format!(
                        "{key}: {}",
                        if desc.is_empty() { defaults[i] } else { desc }
                    )
                }
            };
            question.push(id("<|reserved_9|>")?);
            markers.push(question.len() as i64);
            question.push(id("<|mask|>")?);
            question.extend(
                tok.ids(&escape(&format!(" {option}")))?
                    .into_iter()
                    .take(per),
            );
            question.push(id("<|reserved_10|>")?);
        }
        question.push(id("<|reserved_11|>")?);
        let room = max
            .checked_sub(question.len() + 2)
            .ok_or_else(|| Error::InvalidRequest("question exceeds model context".into()))?;
        let mut ids = vec![1, id("<|reserved_7|>")?];
        let raw = tok.ids(&escape(&state.map(text).unwrap_or_default()))?;
        let truncated = raw.len() > room;
        ids.extend(raw.into_iter().take(room));
        for marker in &mut markers {
            *marker += ids.len() as i64;
        }
        ids.extend(question);
        Ok(Row {
            ids,
            markers,
            truncated,
        })
    }

    /// Build the prompt and the corresponding groups of acceptable output
    /// token IDs together, so alias selection cannot diverge.
    pub fn chat(
        &self,
        tok: &impl Encode,
        state: Option<&Value>,
        images: &str,
    ) -> Result<(String, Vec<Vec<i64>>), Error> {
        let mut s = format!("<|startoftext|><|im_start|>user\n{images}");
        if let Some(state) = state {
            let raw = match state {
                Value::String(t) => t.clone(),
                _ => serde_json::to_string_pretty(state).map_err(failure)?,
            };
            s.push_str(&format!("{}\n\n\nQUESTION:\n", chat_text(&raw)));
        }
        s.push_str(&chat_text(&self.instructions));
        let mut groups = Vec::new();
        match self.kind {
            Kind::Noul => {
                for (i, label) in [(1, "Yes"), (0, "No")] {
                    let desc = &self.options[i].1;
                    if !desc.is_empty() {
                        s.push_str(&format!("\n{label}: {}", chat_text(desc)));
                    }
                    let mut group = Vec::new();
                    for spelling in [label.to_lowercase(), label.into(), label.to_uppercase()] {
                        if let [id] = tok.ids(&spelling)?.as_slice()
                            && !group.contains(id)
                        {
                            group.push(*id);
                        }
                    }
                    groups.push(group);
                }
                s.push_str("\n\nReply with yes or no only.");
            }
            Kind::Score => {
                s.push('\n');
                for (key, level) in &self.options {
                    s.push_str(&format!("\n{key} {}", chat_text(level)));
                    let ids = tok.ids(key)?;
                    if ids.len() != 1 {
                        return Err(failure("expected single-token score levels"));
                    }
                    groups.push(ids);
                }
                s.push_str(&format!(
                    "\n\nReply with a single digit 0-{} only.",
                    self.options.len() - 1
                ));
            }
            Kind::Choice => {
                s.push_str("\n\nOptions:");
                let letters = self.options.iter().all(|(k, _)| {
                    k.trim().chars().count() == 1 && k.trim().starts_with(char::is_alphabetic)
                });
                let mut used = HashSet::new();
                let mut fallback = ('A'..='Z')
                    .map(String::from)
                    .chain((0..100).map(|i| format!("{i:02}")))
                    .chain(('a'..='z').map(String::from))
                    .chain((0..200).map(|i| format!("#{i}")))
                    .chain(('A'..='Z').flat_map(|a| ('A'..='Z').map(move |b| format!("{a}{b}"))));
                for (i, (key, desc)) in self.options.iter().enumerate() {
                    let mut code = if letters {
                        key.trim().into()
                    } else if self.options.len() <= 26 {
                        char::from(b'A' + i as u8).to_string()
                    } else {
                        format!("{i:02}")
                    };
                    let mut group = loop {
                        if let [id] = tok.ids(&code)?.as_slice()
                            && used.insert(*id)
                        {
                            break vec![*id];
                        }
                        code = fallback.next().ok_or_else(|| {
                            Error::InvalidRequest("no single-token alias left".into())
                        })?;
                    };
                    if let [id] = tok.ids(&format!(" {code}"))?.as_slice()
                        && *id != group[0]
                    {
                        group.push(*id);
                    }
                    groups.push(group);
                    let desc = if desc.is_empty() {
                        key.replace('_', " ")
                    } else {
                        desc.clone()
                    };
                    s.push_str(&format!("\n{code} {}", chat_text(&desc)));
                }
                s.push_str("\n\nReply with the option code only.");
            }
        }
        s.push_str("<|im_end|>\n<|im_start|>assistant\n");
        Ok((s, groups))
    }

    pub fn answer(&self, logits: &[f64], model: Model) -> Result<Answer, Error> {
        if logits.len() != self.options.len() {
            return Err(failure("wrong logit count"));
        }
        let p = softmax(logits)?;
        let mut best = 0;
        for i in 1..p.len() {
            if p[i] > p[best] {
                best = i;
            }
        }
        let confidence = Some(p[best]);
        let extra = Fields::new();
        if self.kind == Kind::Noul {
            // Omni reads [false, true], 3B reads [yes, no].
            return Ok(Answer::Noul {
                noul: p[usize::from(model == Model::Omni)],
                confidence,
                extra,
            });
        }
        let probabilities = Some(
            self.options
                .iter()
                .zip(&p)
                .map(|((key, _), v)| (key.clone(), *v))
                .collect(),
        );
        if self.kind == Kind::Choice {
            Ok(Answer::Choice {
                choice: self.options[best].0.clone(),
                probabilities,
                confidence,
                extra,
            })
        } else {
            let score = p.iter().enumerate().map(|(i, v)| i as f64 * v).sum();
            let legend = Some(
                self.options
                    .iter()
                    .map(|(k, d)| (k.clone(), Value::String(d.clone())))
                    .collect(),
            );
            Ok(Answer::Score {
                score,
                legend,
                probabilities,
                confidence,
                extra,
            })
        }
    }
}

pub(super) fn readout(groups: &[Vec<i64>], last: &[f32]) -> Result<Vec<f64>, Error> {
    groups
        .iter()
        .map(|group| {
            group
                .iter()
                .filter_map(|&id| last.get(id as usize))
                .copied()
                .reduce(f32::max)
                .map(f64::from)
                .ok_or_else(|| failure("missing option token in logits"))
        })
        .collect()
}

fn softmax(logits: &[f64]) -> Result<Vec<f64>, Error> {
    let max = logits.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let mut p: Vec<_> = logits.iter().map(|v| (v - max).exp()).collect();
    let sum: f64 = p.iter().sum();
    if !sum.is_finite() || sum == 0.0 {
        return Err(failure("invalid logits"));
    }
    for v in &mut p {
        *v /= sum;
    }
    Ok(p)
}

#[cfg(test)]
#[path = "../../tests/local/prompt.rs"]
mod tests;
