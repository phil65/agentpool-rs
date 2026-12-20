use rune::{El, col, el, row, spacer, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Dialog, Kit, TextArea, TextField,
};
use rune_theme_opencode::icons;

use crate::state::AppState;

pub(super) fn render_providers_modal(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let mut body = col().key("providers-body").w_full().gap(8.0);
    let providers = &s.active_connection().providers;
    let editing_id = s.providers_modal.editing_id.as_deref();

    body = body.child(
        row()
            .key("providers-toolbar")
            .w_full()
            .center_y()
            .child(
                text(format!("{} advertised provider(s)", providers.len()))
                    .font(k.ty.small)
                    .color(k.c.text_muted),
            )
            .child(spacer())
            .child(
                Button::new("Refresh")
                    .variant(ButtonVariant::Outline)
                    .control_size(ControlSize::Regular)
                    .icon(&icons::REFRESH)
                    .on_press(|app: &mut AppState| app.refresh_providers())
                    .build(k),
            ),
    );

    if providers.is_empty() {
        body = body.child(
            text("No LLM providers advertised by the active agent.")
                .font(k.ty.small)
                .color(k.c.text_muted),
        );
    }

    for (ix, prov) in providers.iter().enumerate() {
        let pid = prov.provider_id.clone();
        let pid_edit = pid.clone();
        let pid_disable = pid.clone();
        let is_editing = editing_id == Some(pid.as_str());

        let mut hdr = row()
            .w_full()
            .min_w(0.0)
            .center_y()
            .gap(6.0)
            .child(
                text(prov.provider_id.clone())
                    .font(k.ty.small_medium)
                    .color(k.c.text_base)
                    .truncate()
                    .min_w(0.0),
            )
            .child(
                Badge::new(if prov.required {
                    "Required"
                } else {
                    "Optional"
                })
                .variant(if prov.required {
                    BadgeVariant::Warning
                } else {
                    BadgeVariant::Subtle
                })
                .build(k),
            );
        if let Some(cur) = &prov.current {
            hdr = hdr.child(
                Badge::new(cur.api_type.label().to_string())
                    .variant(BadgeVariant::Accent)
                    .build(k),
            );
        }
        hdr = hdr.child(spacer()).child(
            Button::new(if is_editing { "Cancel" } else { "Configure" })
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .on_press(move |app: &mut AppState| {
                    if app.providers_modal.editing_id.as_deref() == Some(pid_edit.as_str()) {
                        app.providers_modal.editing_id = None;
                        app.providers_modal.error = None;
                    } else {
                        app.open_provider_editor(&pid_edit);
                    }
                })
                .build(k),
        );
        if !prov.required && prov.current.is_some() {
            hdr = hdr.child(
                Button::new("Disable")
                    .variant(ButtonVariant::Danger)
                    .control_size(ControlSize::Regular)
                    .on_press(move |app: &mut AppState| app.disable_provider(pid_disable.clone()))
                    .build(k),
            );
        }

        let mut card = col()
            .key(format!("prov-{ix}"))
            .w_full()
            .padding(10.0)
            .gap(6.0)
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(
                1.0,
                if is_editing {
                    k.c.border_focus
                } else {
                    k.c.border_muted
                },
            )
            .child(hdr)
            .child(
                text(
                    prov.current
                        .as_ref()
                        .map(|c| c.base_url.clone())
                        .unwrap_or_else(|| "Not configured".into()),
                )
                .font(k.ty.mono)
                .color(k.c.text_muted)
                .truncate(),
            );

        if is_editing {
            let mut proto_row = row().key(format!("prov-protos-{ix}")).gap(6.0).flex_wrap();
            for (pix, proto) in prov.supported.iter().enumerate() {
                let is_sel = &s.providers_modal.protocol == proto;
                let proto_clone = proto.clone();
                proto_row = proto_row.child(
                    el().key(format!("prov-proto-{ix}-{pix}")).child(
                        Button::new(proto.label().to_string())
                            .variant(if is_sel {
                                ButtonVariant::Contrast
                            } else {
                                ButtonVariant::Outline
                            })
                            .control_size(ControlSize::Regular)
                            .on_press(move |app: &mut AppState| {
                                app.providers_modal.protocol = proto_clone.clone();
                            })
                            .build(k),
                    ),
                );
            }
            let mut form = col()
                .key(format!("prov-form-{ix}"))
                .w_full()
                .gap(8.0)
                .pt(4.0)
                .child(proto_row)
                .child(
                    TextField::new("Base URL", &s.providers_modal.base_url)
                        .placeholder("https://api.openai.com/v1")
                        .on_edit(|app: &mut AppState| &mut app.providers_modal.base_url)
                        .build(k),
                )
                .child(
                    col()
                        .w_full()
                        .gap(4.0)
                        .child(
                            text("Headers (Header: Value, one per line)")
                                .font(k.ty.small_medium)
                                .color(k.c.text_base),
                        )
                        .child(
                            TextArea::new(&s.providers_modal.headers)
                                .width(None)
                                .placeholder("Authorization: Bearer sk-…")
                                .auto_grow(2, 4)
                                .on_edit(|app: &mut AppState| &mut app.providers_modal.headers)
                                .build(k),
                        ),
                );
            if let Some(err) = &s.providers_modal.error {
                form = form.child(text(err.clone()).font(k.ty.small).color(k.c.danger.fg));
            }
            form = form.child(
                row().w_full().child(spacer()).child(
                    Button::new("Save provider")
                        .variant(ButtonVariant::Contrast)
                        .control_size(ControlSize::Regular)
                        .on_press(|app: &mut AppState| app.save_provider_form())
                        .build(k),
                ),
            );
            card = card.child(form);
        }

        body = body.child(card);
    }

    Dialog::new("dialog-providers", "LLM Providers")
        .open(true)
        .width(620.0)
        .height(520.0)
        .body_scrollable(true)
        .click_outside(true)
        .on_close(|app: &mut AppState| {
            app.providers_modal.editing_id = None;
            app.active_modal = None;
        })
        .child(body)
        .build(k, layer);
}
