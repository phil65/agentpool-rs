//! Interactive ACP v2 elicitation forms backed by `gpui-kit`'s `questionnaire` widget.
//!
//! Each field gets the widget its schema asks for (number inputs with steppers and range,
//! date pickers for `date` / `date-time`, example placeholders for `email` / `uri`), a hint
//! describing its constraints, and a validator: a form cannot be submitted while an answer
//! violates the schema (see `services::agent::elicitation_validation`).

use std::collections::HashMap;

use gpui_kit::{
    App, AppContext as _, Entity, IntoElement, ParentElement as _, SharedString, Styled as _,
    Subscription, Window,
    component::{
        ActiveTheme as _,
        calendar::Date,
        date_picker::{DatePicker, DatePickerEvent, DatePickerState},
        input::{InputState, NumberInput},
        label::Label,
        questionnaire::{
            Questionnaire, QuestionnaireActions, QuestionnaireChoice,
            QuestionnaireChoiceDefinition, QuestionnaireChoiceDescription, QuestionnaireChoices,
            QuestionnaireError, QuestionnaireInput, QuestionnaireInputDefinition,
            QuestionnaireItem, QuestionnaireItemDefinition, QuestionnaireProgress,
            QuestionnaireState, QuestionnaireSubmission,
        },
        time_field::TimePrecision,
    },
    div,
    prelude::FluentBuilder as _,
};
use jiff::tz::TimeZone;

use agentpool_core::services::agent::{
    ElicitationField, ElicitationFieldKind, ElicitationModeUi, ElicitationValue,
    PendingElicitation, TextFormat,
    elicitation_validation::{
        check_choice_count, constraint_hint, format_placeholder, parse_freeform,
    },
};

/// A form elicitation's questionnaire plus the extra widgets some fields render instead of a
/// plain text input. Every freeform answer still lives in the questionnaire's own input
/// state, which these widgets edit.
pub struct ElicitationForm {
    pub questionnaire: Entity<QuestionnaireState>,
    /// Integer / number fields, rendered as [`NumberInput`] over their questionnaire input.
    pub(crate) number_inputs: HashMap<String, Entity<InputState>>,
    /// `date` / `date-time` text fields; a pick is written into the field's answer.
    pub(crate) date_pickers: HashMap<String, Entity<DatePickerState>>,
    _subscriptions: Vec<Subscription>,
}

/// Build the form for a form-mode elicitation (`None` for URL mode or an empty schema).
pub fn create_elicitation_form(
    elicit: &PendingElicitation,
    window: &mut Window,
    cx: &mut App,
) -> Option<ElicitationForm> {
    let ElicitationModeUi::Form { fields, .. } = &elicit.mode else {
        return None;
    };
    if fields.is_empty() {
        return None;
    }

    let mut defs = Vec::with_capacity(fields.len());
    let mut number_inputs = HashMap::new();
    let mut pending_pickers: Vec<(String, Entity<DatePickerState>, bool)> = Vec::new();

    for field in fields {
        let mut def = QuestionnaireItemDefinition::new(field.name.clone(), field.label.clone())
            .with_required(field.required);
        if let Some(desc) = &field.description {
            def = def.with_description(desc.clone());
        }

        match &field.kind {
            ElicitationFieldKind::Text {
                default, format, ..
            } => {
                let placeholder = format
                    .as_ref()
                    .and_then(format_placeholder)
                    .map(str::to_string)
                    .or_else(|| field.description.clone())
                    .unwrap_or_else(|| format!("Enter {}", field.label));
                let input = text_input(placeholder, default.clone(), window, cx);
                if let Some(format @ (TextFormat::Date | TextFormat::DateTime)) = format {
                    let with_time = matches!(format, TextFormat::DateTime);
                    let picker = date_picker(with_time, default.as_deref(), window, cx);
                    pending_pickers.push((field.name.clone(), picker, with_time));
                }
                def = def
                    .with_input(QuestionnaireInputDefinition::new(
                        input,
                        field.label.clone(),
                    ))
                    .with_validator(freeform_validator(field.kind.clone()));
            }
            ElicitationFieldKind::Integer {
                default,
                minimum,
                maximum,
            } => {
                let input = number_input(
                    "Enter a whole number",
                    r"^-?\d*$",
                    minimum.map(|v| v as f64),
                    maximum.map(|v| v as f64),
                    default.map(|v| v.to_string()),
                    window,
                    cx,
                );
                number_inputs.insert(field.name.clone(), input.clone());
                def = def
                    .with_input(QuestionnaireInputDefinition::new(
                        input,
                        field.label.clone(),
                    ))
                    .with_validator(freeform_validator(field.kind.clone()));
            }
            ElicitationFieldKind::Number {
                default,
                minimum,
                maximum,
            } => {
                let input = number_input(
                    "Enter a number",
                    r"^-?(\d+\.?\d*|\.\d*)?([eE][-+]?\d*)?$",
                    *minimum,
                    *maximum,
                    default.map(|v| v.to_string()),
                    window,
                    cx,
                );
                number_inputs.insert(field.name.clone(), input.clone());
                def = def
                    .with_input(QuestionnaireInputDefinition::new(
                        input,
                        field.label.clone(),
                    ))
                    .with_validator(freeform_validator(field.kind.clone()));
            }
            ElicitationFieldKind::Boolean { default } => {
                def = def
                    .with_choice(
                        QuestionnaireChoiceDefinition::new("true", "Yes")
                            .with_default_selected(*default == Some(true)),
                    )
                    .with_choice(
                        QuestionnaireChoiceDefinition::new("false", "No")
                            .with_default_selected(*default == Some(false)),
                    );
            }
            ElicitationFieldKind::SingleSelect { options, default } => {
                let choices = options.iter().map(|opt| {
                    let mut c =
                        QuestionnaireChoiceDefinition::new(opt.value.clone(), opt.label.clone())
                            .with_default_selected(default.as_deref() == Some(opt.value.as_str()));
                    if let Some(desc) = &opt.description {
                        c = c.with_description(desc.clone());
                    }
                    c
                });
                def = def.with_choices(choices);
            }
            ElicitationFieldKind::MultiSelect {
                options, defaults, ..
            } => {
                let choices = options.iter().map(|opt| {
                    let mut c =
                        QuestionnaireChoiceDefinition::new(opt.value.clone(), opt.label.clone())
                            .with_default_selected(defaults.iter().any(|d| d == &opt.value));
                    if let Some(desc) = &opt.description {
                        c = c.with_description(desc.clone());
                    }
                    c
                });
                let kind = field.kind.clone();
                def = def
                    .with_multiple(true)
                    .with_choices(choices)
                    .with_validator(move |ctx| {
                        check_choice_count(&kind, ctx.answer().choices().len())
                            .map_err(SharedString::from)
                    });
            }
        }

        defs.push(def);
    }

    let mut error: Option<String> = None;
    let questionnaire = cx.new(|cx| match QuestionnaireState::new(defs, cx) {
        Ok(state) => state,
        Err(err) => {
            error = Some(err.to_string());
            QuestionnaireState::new(Vec::new(), cx).expect("empty questionnaire is valid")
        }
    });
    if let Some(err) = error {
        tracing::warn!("Failed to build QuestionnaireState for elicitation: {err}");
        return None;
    }

    let mut date_pickers = HashMap::new();
    let mut subscriptions = Vec::new();
    for (name, picker, with_time) in pending_pickers {
        let questionnaire = questionnaire.downgrade();
        let item = name.clone();
        subscriptions.push(window.subscribe(
            &picker,
            cx,
            move |_, event: &DatePickerEvent, window, cx| {
                let DatePickerEvent::Change(value) = event;
                let text = value
                    .start()
                    .map(|picked| format_picked(picked, with_time))
                    .unwrap_or_default();
                let _ = questionnaire.update(cx, |q, cx| {
                    let _ = q.set_input_value(&item, text, window, cx);
                });
            },
        ));
        date_pickers.insert(name, picker);
    }

    Some(ElicitationForm {
        questionnaire,
        number_inputs,
        date_pickers,
        _subscriptions: subscriptions,
    })
}

fn freeform_validator(
    kind: ElicitationFieldKind,
) -> impl Fn(
    &gpui_kit::component::questionnaire::QuestionnaireValidationContext,
) -> Result<(), SharedString>
+ 'static {
    move |ctx| {
        let raw = ctx.answer().freeform().map(|s| s.as_ref()).unwrap_or("");
        parse_freeform(&kind, raw)
            .map(|_| ())
            .map_err(SharedString::from)
    }
}

fn text_input(
    placeholder: String,
    default: Option<String>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<InputState> {
    cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder(placeholder);
        if let Some(val) = default {
            s.set_value(&val, window, cx);
        }
        s
    })
}

/// A numeric input: `pattern` rejects keystrokes that cannot become a number, and
/// `minimum` / `maximum` bound the stepper buttons (typed values are range-checked by the
/// field's validator).
fn number_input(
    placeholder: &'static str,
    pattern: &str,
    minimum: Option<f64>,
    maximum: Option<f64>,
    default: Option<String>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<InputState> {
    let pattern = regex::Regex::new(pattern).expect("valid number pattern");
    cx.new(|cx| {
        let mut s = InputState::new(window, cx)
            .placeholder(placeholder)
            .pattern(pattern)
            .step(1.0);
        if let Some(min) = minimum {
            s = s.min(min);
        }
        if let Some(max) = maximum {
            s = s.max(max);
        }
        if let Some(val) = default {
            s.set_value(&val, window, cx);
        }
        s
    })
}

fn date_picker(
    with_time: bool,
    default: Option<&str>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<DatePickerState> {
    cx.new(|cx| {
        let mut picker = DatePickerState::new(window, cx);
        if with_time {
            picker = picker.time_precision(TimePrecision::Minute);
        }
        match default.map(str::trim) {
            Some(raw) if with_time => {
                if let Ok(ts) = raw.parse::<jiff::Timestamp>() {
                    let local = ts.to_zoned_datetime(TimeZone::system()).datetime();
                    picker.set_date_time(local, window, cx);
                }
            }
            Some(raw) => {
                if let Ok(date) = raw.parse::<jiff::civil::Date>() {
                    picker.set_date(Date::Single(Some(date)), window, cx);
                }
            }
            None => {}
        }
        picker
    })
}

/// Format a picked value as the schema's `date` (`YYYY-MM-DD`) or `date-time` (RFC 3339 with
/// the local UTC offset).
fn format_picked(picked: jiff::civil::DateTime, with_time: bool) -> String {
    if !with_time {
        return picked.date().to_string();
    }
    match picked.to_zoned_datetime(TimeZone::system()) {
        Ok(zoned) => zoned.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string(),
        Err(_) => format!("{}Z", picked.strftime("%Y-%m-%dT%H:%M:%S")),
    }
}

/// Convert a submitted [`QuestionnaireSubmission`] back into typed ACP v2 elicitation values.
///
/// Freeform answers were validated before the questionnaire allowed submission, so parsing
/// cannot fail here; should it anyway, the field is logged and left out.
pub fn submission_to_values(
    fields: &[ElicitationField],
    submission: &QuestionnaireSubmission,
) -> Vec<(String, ElicitationValue)> {
    let mut out = Vec::new();
    for field in fields {
        let Some(answer) = submission.answer(&field.name) else {
            continue;
        };
        if answer.is_empty() {
            continue;
        }
        let value = match &field.kind {
            ElicitationFieldKind::Text { .. }
            | ElicitationFieldKind::Integer { .. }
            | ElicitationFieldKind::Number { .. } => {
                let raw = answer.freeform().map(|s| s.as_ref()).unwrap_or("");
                match parse_freeform(&field.kind, raw) {
                    Ok(value) => Some(value),
                    Err(err) => {
                        tracing::warn!(
                            "Elicitation field `{}` failed validation: {err}",
                            field.name
                        );
                        None
                    }
                }
            }
            ElicitationFieldKind::Boolean { .. } => answer
                .choices()
                .first()
                .map(|c| ElicitationValue::Boolean(c.as_ref() == "true")),
            ElicitationFieldKind::SingleSelect { .. } => answer
                .choices()
                .first()
                .map(|c| ElicitationValue::String(c.to_string())),
            ElicitationFieldKind::MultiSelect { .. } => Some(ElicitationValue::StringArray(
                answer.choices().iter().map(|c| c.to_string()).collect(),
            )),
        };
        if let Some(v) = value {
            out.push((field.name.clone(), v));
        }
    }
    out
}

/// Render the current step of a form-mode elicitation.
pub fn render_elicitation_questionnaire(
    form: &ElicitationForm,
    fields: &[ElicitationField],
    cx: &App,
) -> impl IntoElement {
    let state = &form.questionnaire;
    let current_name = state.read(cx).current_item().cloned();
    let current_field = current_name
        .as_deref()
        .and_then(|name| fields.iter().find(|f| f.name == name));

    let mut q = Questionnaire::new(state).flex().flex_col().gap_2();

    if fields.len() > 1 {
        q = q.child(QuestionnaireProgress::new(state));
    }

    if let Some(field) = current_field {
        let item_name: SharedString = field.name.clone().into();
        let mut item = QuestionnaireItem::new(state, item_name.clone())
            .flex()
            .flex_col()
            .gap_1()
            .child(Label::new(field.label.clone()).text_sm())
            .when_some(field.description.clone(), |d, desc| {
                d.child(
                    Label::new(desc)
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                )
            })
            .when_some(constraint_hint(&field.kind), |d, hint| {
                d.child(
                    Label::new(hint)
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                )
            });

        match &field.kind {
            ElicitationFieldKind::Boolean { .. } => {
                item = item.child(
                    QuestionnaireChoices::new(state, item_name.clone())
                        .child(
                            QuestionnaireChoice::new(state, item_name.clone(), "true").child("Yes"),
                        )
                        .child(
                            QuestionnaireChoice::new(state, item_name.clone(), "false").child("No"),
                        ),
                );
            }
            ElicitationFieldKind::SingleSelect { options, .. }
            | ElicitationFieldKind::MultiSelect { options, .. } => {
                let mut choices = QuestionnaireChoices::new(state, item_name.clone());
                for opt in options {
                    let choice = QuestionnaireChoice::new(
                        state,
                        item_name.clone(),
                        SharedString::from(opt.value.clone()),
                    )
                    .child(opt.label.clone())
                    .when_some(opt.description.clone(), |c, desc| {
                        c.child(QuestionnaireChoiceDescription::new().child(desc))
                    });
                    choices = choices.child(choice);
                }
                item = item.child(choices);
            }
            ElicitationFieldKind::Integer { .. } | ElicitationFieldKind::Number { .. } => {
                item = match form.number_inputs.get(&field.name) {
                    Some(input) => item.child(
                        NumberInput::new(input)
                            .accessibility_label(field.label.clone())
                            .stepper(true),
                    ),
                    None => item.child(QuestionnaireInput::new(state, item_name.clone())),
                };
            }
            ElicitationFieldKind::Text { .. } => {
                item = match form.date_pickers.get(&field.name) {
                    Some(picker) => item.child(DatePicker::new(picker)),
                    None => item.child(QuestionnaireInput::new(state, item_name.clone())),
                };
            }
        }
        item = item.child(QuestionnaireError::new(state, item_name));
        q = q.child(item);
    }

    q = q.child(QuestionnaireActions::new(state));

    div().w_full().child(q)
}
