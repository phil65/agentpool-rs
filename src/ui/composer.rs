//! Prompt composer widget (attachments, slash commands strip, textarea, multi-config bar, send/cancel).

use gpui_kit::{
    Context, Div, InteractiveElement as _, ParentElement as _, SharedString, Styled as _,
    component::{
        ActiveTheme as _, Disableable as _, Icon, Sizable as _,
        attachment::{Attachment, AttachmentContent, AttachmentTitle},
        button::*, h_flex, input::Textarea, label::Label, select::Select, separator::Separator,
        switch::Switch,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};

use crate::{chat::ChatAI, services::agent::ConfigOptionKindUi};

pub(crate) fn render_composer(chat: &ChatAI, cx: &mut Context<ChatAI>) -> Div {
    let is_connected = chat.connection_status.is_connected();
    let is_running = chat.thread.read(cx).is_running();
    let commands = chat.thread.read(cx).available_commands().to_vec();
    let config_options = chat.thread.read(cx).config_options().to_vec();

    let mut form_header = div()
        .flex()
        .flex_wrap()
        .gap_1()
        .p_2()
        .justify_start()
        .items_center()
        .child(
            Button::new("add-file")
                .icon(Icon::empty().path("icons/paperclip.svg"))
                .ghost()
                .mr_1()
                .disabled(!is_connected)
                .on_click(cx.listener(ChatAI::on_attach_file)),
        )
        .child(Separator::vertical());

    if chat.attached_files.is_empty() {
        form_header = form_header.child(
            Label::new(chat.attachment_label())
                .id("composer-att-label")
                .pl_2(),
        );
    } else {
        for (att_ix, path) in chat.attached_files.iter().enumerate() {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string();
            let att_id: SharedString = format!("composer-att-{att_ix}").into();
            form_header = form_header.child(
                Attachment::new()
                    .id(att_id)
                    .small()
                    .content(AttachmentContent::new().title(AttachmentTitle::new(name)))
                    .on_remove(cx.listener(move |this, _, _, cx| {
                        this.remove_attached_file(att_ix, cx);
                    })),
            );
        }
    }

    let commands_strip = (!commands.is_empty() && is_connected).then(|| {
        let mut strip = h_flex().px_2().pb_1().gap_1().flex_wrap().items_center();
        for (cmd_ix, cmd) in commands.iter().take(8).enumerate() {
            let cmd_name = cmd.name.clone();
            let tooltip = match &cmd.input_hint {
                Some(hint) => format!("/{} {} — {}", cmd.name, hint, cmd.description),
                None => format!("/{} — {}", cmd.name, cmd.description),
            };
            strip = strip.child(
                Button::new(SharedString::from(format!("slash-cmd-{cmd_ix}")))
                    .xsmall()
                    .ghost()
                    .label(format!("/{}", cmd.name))
                    .tooltip(tooltip)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.insert_slash_command(&cmd_name, window, cx);
                    })),
            );
        }
        strip
    });

    let config_slot = if !config_options.is_empty() && is_connected {
        let mut row = h_flex().flex_wrap().gap_3().pl_2().items_center();
        for (opt_ix, opt) in config_options.into_iter().enumerate() {
            match opt.kind {
                ConfigOptionKindUi::Select { .. } => {
                    if let Some((select_state, _)) = chat.config_selects.get(&opt.id) {
                        row = row.child(
                            div()
                                .id(("cfg-select-wrap", opt_ix))
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    Label::new(opt.name)
                                        .id(("cfg-select-label", opt_ix))
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground),
                                )
                                .child(Select::new(select_state).appearance(false)),
                        );
                    }
                }
                ConfigOptionKindUi::Boolean { current_value } => {
                    let opt_id = opt.id.clone();
                    let switch_id: SharedString = format!("cfg-bool-{opt_ix}").into();
                    let mut sw = Switch::new(switch_id)
                        .small()
                        .checked(current_value)
                        .label(opt.name)
                        .on_change(cx.listener(move |this, checked: &bool, _, cx| {
                            this.set_boolean_config_option(opt_id.clone(), *checked, cx);
                        }));
                    if let Some(desc) = opt.description {
                        sw = sw.tooltip(desc);
                    }
                    row = row.child(sw);
                }
            }
        }
        row
    } else {
        h_flex().gap_1().pl_2().items_center().child(
            Label::new(if is_connected { "ACP v2" } else { "Offline" })
                .id("composer-mode-label")
                .text_xs()
                .text_color(cx.theme().muted_foreground),
        )
    };

    let submit_controls = h_flex()
        .gap_1()
        .items_center()
        .flex_shrink_0()
        .when(is_running, |d| {
            d.child(
                Button::new("cancel-turn")
                    .rounded_full()
                    .small()
                    .danger()
                    .icon(Icon::empty().path("icons/x.svg"))
                    .tooltip("Cancel active work")
                    .on_click(cx.listener(ChatAI::on_cancel_turn)),
            )
        })
        .child(
            Button::new("send")
                .rounded_full()
                .bg(cx.theme().accent)
                .disabled(!is_connected)
                .icon(Icon::empty().path("icons/move-up.svg"))
                .tooltip(if is_running {
                    "Queue follow-up prompt"
                } else {
                    "Send prompt"
                })
                .on_click(cx.listener(ChatAI::on_submit_prompt)),
        );

    let form_footer = div()
        .flex()
        .gap_2()
        .p_2()
        .justify_between()
        .items_center()
        .child(config_slot)
        .child(submit_controls);

    div()
        .flex()
        .flex_col()
        .justify_between()
        .rounded_2xl()
        .border_1()
        .border_color(cx.theme().border.opacity(0.8))
        .bg(cx.theme().popover)
        .min_h(px(150.))
        .shadow_lg()
        .w_full()
        .child(
            div()
                .flex()
                .flex_col()
                .child(form_header)
                .when_some(commands_strip, |d, strip| d.child(strip))
                .child(
                    Textarea::new(&chat.text_input)
                        .appearance(false)
                        .disabled(!is_connected),
                ),
        )
        .child(form_footer)
}
