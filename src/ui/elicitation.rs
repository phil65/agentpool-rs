//! Interactive ACP v2 elicitation helpers backed by `gpui-kit`'s `questionnaire` widget.

use gpui_kit::{
    App, AppContext as _, Entity, IntoElement, ParentElement as _, SharedString, Styled as _,
    Window,
    component::{
        ActiveTheme as _,
        input::InputState,
        label::Label,
        questionnaire::{
            Questionnaire, QuestionnaireActions, QuestionnaireChoice,
            QuestionnaireChoiceDefinition, QuestionnaireChoiceDescription, QuestionnaireChoices,
            QuestionnaireError, QuestionnaireInput, QuestionnaireInputDefinition,
            QuestionnaireItem, QuestionnaireItemDefinition, QuestionnaireProgress,
            QuestionnaireState, QuestionnaireSubmission,
        },
    },
    div,
    prelude::FluentBuilder as _,
};

use crate::services::agent::{
    ElicitationField, ElicitationFieldKind, ElicitationModeUi, ElicitationValue, PendingElicitation,
};

/// Build a [`QuestionnaireState`] directly (returning `Option<Entity<QuestionnaireState>>`).
pub fn create_elicitation_questionnaire(
    elicit: &PendingElicitation,
    window: &mut Window,
    cx: &mut App,
) -> Option<Entity<QuestionnaireState>> {
    let ElicitationModeUi::Form { fields, .. } = &elicit.mode else {
        return None;
    };
    if fields.is_empty() {
        return None;
    }

    let mut defs = Vec::with_capacity(fields.len());
    for field in fields {
        let mut def = QuestionnaireItemDefinition::new(field.name.clone(), field.label.clone())
            .with_required(field.required);
        if let Some(desc) = &field.description {
            def = def.with_description(desc.clone());
        }

        match &field.kind {
            ElicitationFieldKind::Text { default } => {
                let default_val = default.clone();
                let placeholder = field
                    .description
                    .clone()
                    .unwrap_or_else(|| format!("Enter {}", field.label));
                let input = cx.new(|cx| {
                    let mut s = InputState::new(window, cx).placeholder(placeholder);
                    if let Some(val) = default_val {
                        s.set_value(&val, window, cx);
                    }
                    s
                });
                def = def.with_input(QuestionnaireInputDefinition::new(
                    input,
                    field.label.clone(),
                ));
            }
            ElicitationFieldKind::Integer { default } => {
                let default_val = default.map(|v| v.to_string());
                let input = cx.new(|cx| {
                    let mut s = InputState::new(window, cx).placeholder("Enter integer");
                    if let Some(val) = default_val {
                        s.set_value(&val, window, cx);
                    }
                    s
                });
                def = def.with_input(QuestionnaireInputDefinition::new(
                    input,
                    field.label.clone(),
                ));
            }
            ElicitationFieldKind::Number { default } => {
                let default_val = default.map(|v| v.to_string());
                let input = cx.new(|cx| {
                    let mut s = InputState::new(window, cx).placeholder("Enter number");
                    if let Some(val) = default_val {
                        s.set_value(&val, window, cx);
                    }
                    s
                });
                def = def.with_input(QuestionnaireInputDefinition::new(
                    input,
                    field.label.clone(),
                ));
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
            ElicitationFieldKind::MultiSelect { options, defaults } => {
                let choices = options.iter().map(|opt| {
                    let mut c =
                        QuestionnaireChoiceDefinition::new(opt.value.clone(), opt.label.clone())
                            .with_default_selected(defaults.iter().any(|d| d == &opt.value));
                    if let Some(desc) = &opt.description {
                        c = c.with_description(desc.clone());
                    }
                    c
                });
                def = def.with_multiple(true).with_choices(choices);
            }
        }

        defs.push(def);
    }

    let mut error: Option<String> = None;
    let entity = cx.new(|cx| match QuestionnaireState::new(defs, cx) {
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
    Some(entity)
}

/// Convert a submitted [`QuestionnaireSubmission`] back into typed ACP v2 elicitation values.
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
            ElicitationFieldKind::Text { .. } => answer
                .freeform()
                .map(|s| ElicitationValue::String(s.to_string())),
            ElicitationFieldKind::Integer { .. } => answer
                .freeform()
                .and_then(|s| s.trim().parse::<i64>().ok())
                .map(ElicitationValue::Integer),
            ElicitationFieldKind::Number { .. } => answer
                .freeform()
                .and_then(|s| s.trim().parse::<f64>().ok())
                .map(ElicitationValue::Number),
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

/// Render the current step of a [`QuestionnaireState`] for a form-mode elicitation.
pub fn render_elicitation_questionnaire(
    state: &Entity<QuestionnaireState>,
    fields: &[ElicitationField],
    cx: &App,
) -> impl IntoElement {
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
            ElicitationFieldKind::Text { .. }
            | ElicitationFieldKind::Integer { .. }
            | ElicitationFieldKind::Number { .. } => {
                item = item.child(QuestionnaireInput::new(state, item_name.clone()));
            }
        }

        item = item.child(QuestionnaireError::new(state, item_name));
        q = q.child(item);
    }

    q = q.child(QuestionnaireActions::new(state));

    div().w_full().child(q)
}
