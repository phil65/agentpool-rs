use rune::{El, col, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Dialog, Kit};
use schema_form::form_view;

use crate::state::AppState;

/// A dialog with the form of a JSON Schema.
pub(super) fn render_form_modal(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let Some(modal) = &s.form_modal else {
        return;
    };
    let body = form_view(&modal.form, "schema-form", k, |app: &mut AppState| {
        app.form_modal.as_mut().map(|modal| &mut modal.form)
    });
    let summary = modal.form.summary().unwrap_or_default();
    let footer = row().w_full().gap(8.0).center_y().child(
        text(summary)
            .key("form-summary")
            .font(k.ty.small)
            .color(k.c.danger.fg)
            .grow(1.0)
            .min_w(0.0)
            .wrap(),
    );
    let footer = footer.child(
        Button::new("Submit")
            .variant(ButtonVariant::Contrast)
            .control_size(ControlSize::Regular)
            .on_press(|app: &mut AppState| app.submit_form_modal())
            .build(k),
    );
    Dialog::new("dialog-form", modal.title.as_str())
        .open(true)
        .width(620.0)
        .height(600.0)
        .body_scrollable(true)
        .click_outside(true)
        .on_close(|app: &mut AppState| app.active_modal = None)
        .footer(footer)
        .child(col().w_full().px(16.0).py(12.0).child(body))
        .build(k, layer);
}
