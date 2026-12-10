//! Interactive workspace overlays: errors, agent stderr tail, auth cards, permission prompts,
//! structured elicitation forms, plan checklists, and queued follow-up messages.

use agentpool_core::services::agent::{
    AuthMethodKindUi, ConnectionStatus, ElicitationDecision, ElicitationFieldKind,
    ElicitationModeUi, PermissionDecision, PlanContentUi, PlanItemStatus,
};
use rune::{El, ScrollSpec, col, el, row, spacer, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ControlSize, ButtonVariant, Callout, Collapsible, Kit, Switch,
    TextField,
};
use rune_theme_opencode::icons;

use crate::state::AppState;

pub fn render_overlays_stack(s: &AppState, k: &Kit) -> Option<El> {
    let mut items: Vec<El> = Vec::new();

    let conn = s.active_connection();
    let session = conn.active_session();
    let thread = session.viewed_thread();

    if let Some(err) = &conn.last_error {
        let mut callout = Callout::danger()
            .title("Agent error")
            .description(err.clone())
            .on_close(|app: &mut AppState| {
                app.active_connection_mut().last_error = None;
            });
        if conn.last_connect_target.is_some() && !conn.is_connected() {
            callout = callout.action(
                Button::new("Reconnect")
                    .variant(ButtonVariant::Outline)
                    .control_size(ControlSize::Regular)
                    .on_press(|app: &mut AppState| app.reconnect_active())
                    .build(k),
            );
        }
        items.push(el().key("overlay-error").w_full().child(callout.build(k)));
    }

    if conn.last_error.is_some() && !conn.stderr_tail.is_empty() {
        let lines = conn
            .stderr_tail
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        let stderr = Collapsible::new(
            format!("Agent stderr ({} lines)", conn.stderr_tail.len()),
            session.stderr_expanded,
        )
        .on_toggle(|app: &mut AppState| {
            let sess = app.active_session_mut();
            sess.stderr_expanded = !sess.stderr_expanded;
        })
        .child(
            el().key("stderr-box")
                .w_full()
                .max_h(120.0)
                .scroll(ScrollSpec::default())
                .padding(8.0)
                .radius(k.radius.sm)
                .fill(k.c.bg_deep)
                .child(text(lines).font(k.ty.mono).color(k.c.text_muted)),
        )
        .build(k);
        items.push(el().key("overlay-stderr").w_full().child(stderr));
    }

    // Authentication card
    if let ConnectionStatus::AuthRequired {
        agent_name,
        methods,
        ..
    } = &conn.status
    {
        let mut method_row = row().key("auth-methods").gap(8.0).wrap();
        for (ix, m) in methods.iter().enumerate() {
            let btn = match &m.kind {
                AuthMethodKindUi::Agent => {
                    let id = m.method_id.clone();
                    let name = m.name.clone();
                    Button::new(m.name.clone())
                        .variant(ButtonVariant::Contrast)
                        .control_size(ControlSize::Regular)
                        .on_press(move |app: &mut AppState| {
                            app.authenticate_method(id.clone(), name.clone())
                        })
                        .build(k)
                }
                AuthMethodKindUi::Terminal {
                    base_command,
                    args,
                    env,
                    ..
                } => {
                    let cmd = base_command.clone();
                    let args = args.clone();
                    let env: std::collections::BTreeMap<String, String> =
                        env.iter().cloned().collect();
                    Button::new(format!("{} (Terminal)", m.name))
                        .variant(ButtonVariant::Outline)
                        .control_size(ControlSize::Regular)
                        .icon(&icons::TERMINAL)
                        .on_press(move |app: &mut AppState| {
                            app.launch_terminal_auth(cmd.clone(), args.clone(), env.clone())
                        })
                        .build(k)
                }
            };
            method_row = method_row.child(el().key(format!("auth-m-{ix}")).child(btn));
        }

        let card = Callout::warning()
            .title(format!("Sign in required for {agent_name}"))
            .description("Select an authentication method advertised by the ACP v2 agent.")
            .child(method_row)
            .build(k);
        items.push(el().key("overlay-auth").w_full().child(card));
    }

    // Pending permission approval bar
    if let Some(perm) = thread.pending_permissions().first() {
        let req_id = perm.request_id;
        let mut opts = row().key("perm-options").gap(6.0).wrap();
        for (ix, opt) in perm.options.iter().enumerate() {
            let opt_id = opt.option_id.clone();
            let variant = if !opt.is_allow {
                ButtonVariant::Danger
            } else if ix == 0 {
                ButtonVariant::Contrast
            } else {
                ButtonVariant::Outline
            };
            opts = opts.child(
                el().key(format!("perm-opt-{ix}")).child(
                    Button::new(opt.name.clone())
                        .variant(variant)
                        .control_size(ControlSize::Regular)
                        .on_press(move |app: &mut AppState| {
                            app.respond_permission(
                                req_id,
                                PermissionDecision::Selected(opt_id.clone()),
                            );
                        })
                        .build(k),
                ),
            );
        }
        opts = opts.child(
            Button::new("Cancel")
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Regular)
                .on_press(move |app: &mut AppState| {
                    app.respond_permission(req_id, PermissionDecision::Cancelled);
                })
                .build(k),
        );

        let desc = perm
            .description
            .clone()
            .unwrap_or_else(|| "Review and approve or reject this action.".into());
        let mut card = Callout::warning()
            .icon(&icons::SHIELD)
            .title(format!("Permission requested: {}", perm.title))
            .description(desc);
        if let Some((command, cwd)) = agentpool_core::shell::permission_command(perm, &session.thread)
        {
            card = card.child(shell_explanation(k, &command, cwd.as_deref()));
        }
        let card = card.child(opts).build(k);
        items.push(el().key("overlay-permission").w_full().child(card));
    }

    // Pending elicitation form / URL card
    if let Some(elicit) = thread.pending_elicitations().first() {
        let req_id = elicit.request_id;
        let mut form_body = col().key("elicit-body").w_full().gap(8.0);

        match &elicit.mode {
            ElicitationModeUi::Url { url, .. } => {
                form_body = form_body.child(
                    text(format!("External URL: {url}"))
                        .font(k.ty.mono)
                        .color(k.c.text_accent),
                );
            }
            ElicitationModeUi::Form { fields, .. } => {
                for (ix, field) in fields.iter().enumerate() {
                    let fname = field.name.clone();
                    let label = if field.required {
                        format!("{} *", field.label)
                    } else {
                        field.label.clone()
                    };
                    let field_el = match &field.kind {
                        ElicitationFieldKind::Boolean { .. } => {
                            let checked = session
                                .elicitation_bools
                                .get(&fname)
                                .copied()
                                .unwrap_or(false);
                            let name_for_cb = fname.clone();
                            Switch::new(checked)
                                .label(label)
                                .on_toggle(move |app: &mut AppState| {
                                    let entry = app
                                        .active_session_mut()
                                        .elicitation_bools
                                        .entry(name_for_cb.clone())
                                        .or_insert(false);
                                    *entry = !*entry;
                                })
                                .build(k)
                        }
                        ElicitationFieldKind::SingleSelect { options, .. } => {
                            let selected = session
                                .elicitation_choices
                                .get(&fname)
                                .and_then(|v| v.first())
                                .cloned();
                            let mut pills = row().key(format!("el-ss-{ix}")).gap(6.0).wrap();
                            for (oix, opt) in options.iter().enumerate() {
                                let is_sel = selected.as_deref() == Some(opt.value.as_str());
                                let val = opt.value.clone();
                                let n = fname.clone();
                                pills = pills.child(
                                    el().key(format!("el-sso-{ix}-{oix}")).child(
                                        Button::new(opt.label.clone())
                                            .variant(if is_sel {
                                                ButtonVariant::Contrast
                                            } else {
                                                ButtonVariant::Outline
                                            })
                                            .control_size(ControlSize::Regular)
                                            .on_press(move |app: &mut AppState| {
                                                app.active_session_mut()
                                                    .elicitation_choices
                                                    .insert(n.clone(), vec![val.clone()]);
                                            })
                                            .build(k),
                                    ),
                                );
                            }
                            col()
                                .gap(4.0)
                                .child(text(label).font(k.ty.small_medium).color(k.c.text_base))
                                .child(pills)
                        }
                        ElicitationFieldKind::MultiSelect { options, .. } => {
                            let selected = session
                                .elicitation_choices
                                .get(&fname)
                                .cloned()
                                .unwrap_or_default();
                            let mut pills = row().key(format!("el-ms-{ix}")).gap(6.0).wrap();
                            for (oix, opt) in options.iter().enumerate() {
                                let is_sel = selected.contains(&opt.value);
                                let val = opt.value.clone();
                                let n = fname.clone();
                                pills = pills.child(
                                    el().key(format!("el-mso-{ix}-{oix}")).child(
                                        Button::new(opt.label.clone())
                                            .variant(if is_sel {
                                                ButtonVariant::Contrast
                                            } else {
                                                ButtonVariant::Outline
                                            })
                                            .control_size(ControlSize::Regular)
                                            .on_press(move |app: &mut AppState| {
                                                let list = app
                                                    .active_session_mut()
                                                    .elicitation_choices
                                                    .entry(n.clone())
                                                    .or_default();
                                                if let Some(pos) =
                                                    list.iter().position(|v| v == &val)
                                                {
                                                    list.remove(pos);
                                                } else {
                                                    list.push(val.clone());
                                                }
                                            })
                                            .build(k),
                                    ),
                                );
                            }
                            col()
                                .gap(4.0)
                                .child(text(label).font(k.ty.small_medium).color(k.c.text_base))
                                .child(pills)
                        }
                        ElicitationFieldKind::Text { .. }
                        | ElicitationFieldKind::Integer { .. }
                        | ElicitationFieldKind::Number { .. } => {
                            let fallback = rune::TextEdit::new("");
                            let edit = session.elicitation_texts.get(&fname).unwrap_or(&fallback);
                            let n = fname.clone();
                            TextField::new(label, edit)
                                .placeholder(field.description.clone().unwrap_or_default())
                                .on_edit_opt(move |app: &mut AppState| {
                                    app.active_session_mut().elicitation_texts.get_mut(&n)
                                })
                                .build(k)
                        }
                    };
                    form_body = form_body.child(el().key(format!("el-field-{ix}")).w_full().child(field_el));
                }
            }
        }

        if let Some(err) = &session.elicitation_error {
            form_body = form_body.child(text(err.clone()).font(k.ty.small).color(k.c.danger.fg));
        }

        let actions = row()
            .key("elicit-actions")
            .gap(6.0)
            .child(
                Button::new("Submit")
                    .variant(ButtonVariant::Contrast)
                    .control_size(ControlSize::Regular)
                    .on_press(move |app: &mut AppState| app.submit_elicitation(req_id))
                    .build(k),
            )
            .child(
                Button::new("Decline")
                    .variant(ButtonVariant::Outline)
                    .control_size(ControlSize::Regular)
                    .on_press(move |app: &mut AppState| {
                        app.respond_elicitation(req_id, ElicitationDecision::Decline)
                    })
                    .build(k),
            )
            .child(
                Button::new("Cancel")
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Regular)
                    .on_press(move |app: &mut AppState| {
                        app.respond_elicitation(req_id, ElicitationDecision::Cancel)
                    })
                    .build(k),
            );
        form_body = form_body.child(actions);

        let card = Callout::info()
            .title(format!("Input requested: {}", elicit.message))
            .child(form_body)
            .build(k);
        items.push(el().key("overlay-elicitation").w_full().child(card));
    }

    // Plan checklist bar
    if let Some(plan) = thread.plans().first() {
        let mut summary = "Agent plan".to_string();
        let mut plan_body = col().key("plan-items").w_full().gap(4.0);
        match &plan.content {
            PlanContentUi::Items(entries) => {
                let done = entries
                    .iter()
                    .filter(|i| i.status == PlanItemStatus::Completed)
                    .count();
                summary = format!("Plan ({done}/{})", entries.len());
                for (ix, item) in entries.iter().enumerate() {
                    let (badge_variant, badge_label) = match &item.status {
                        PlanItemStatus::Completed => (BadgeVariant::Success, "Done"),
                        PlanItemStatus::InProgress => (BadgeVariant::Accent, "Active"),
                        PlanItemStatus::Pending => (BadgeVariant::Subtle, "Pending"),
                        PlanItemStatus::Cancelled => (BadgeVariant::Warning, "Cancelled"),
                        PlanItemStatus::Other(s) => (BadgeVariant::Neutral, s.as_str()),
                    };
                    plan_body = plan_body.child(
                        row()
                            .key(format!("plan-item-{ix}"))
                            .w_full()
                            .center_y()
                            .gap(8.0)
                            .child(Badge::new(badge_label).variant(badge_variant).build(k))
                            .child(
                                text(item.content.clone())
                                    .font(k.ty.small)
                                    .color(k.c.text_base),
                            ),
                    );
                }
            }
            PlanContentUi::Markdown { content, .. } => {
                plan_body = plan_body.child(
                    text(content.clone())
                        .font(k.ty.small)
                        .color(k.c.text_base),
                );
            }
        }
        let bar = el()
            .key("overlay-plan")
            .w_full()
            .padding(8.0)
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_muted)
            .child(
                Collapsible::new(summary, session.plan_expanded)
                    .on_toggle(|app: &mut AppState| {
                        let sess = app.active_session_mut();
                        sess.plan_expanded = !sess.plan_expanded;
                    })
                    .child(plan_body)
                    .build(k),
            );
        items.push(bar);
    }

    // Queued follow-up messages bar
    if !session.message_queue.is_empty() {
        let mut q_col = col()
            .key("overlay-queue")
            .w_full()
            .padding(8.0)
            .gap(6.0)
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_muted)
            .child(
                text(format!(
                    "Queued follow-ups ({})",
                    session.message_queue.len()
                ))
                .font(k.ty.small_medium)
                .color(k.c.text_muted),
            );

        for (ix, item) in session.message_queue.iter().enumerate() {
            let qid = item.id;
            q_col = q_col.child(
                row()
                    .key(format!("queue-item-{ix}"))
                    .w_full()
                    .center_y()
                    .gap(6.0)
                    .child(
                        text(item.content.clone())
                            .font(k.ty.small)
                            .color(k.c.text_base),
                    )
                    .child(spacer())
                    .child(
                        Button::new("Send now")
                            .variant(ButtonVariant::Outline)
                            .control_size(ControlSize::Regular)
                            .icon(&icons::OUTLINE_STEER)
                            .on_press(move |app: &mut AppState| app.steer_queued_message(qid))
                            .build(k),
                    )
                    .child(
                        Button::new("Remove")
                            .variant(ButtonVariant::GhostMuted)
                            .control_size(ControlSize::Regular)
                            .on_press(move |app: &mut AppState| app.remove_queued_message(qid))
                            .build(k),
                    ),
            );
        }
        items.push(q_col);
    }

    if items.is_empty() {
        return None;
    }

    let mut stack = col()
        .key("overlays-stack")
        .w_full()
        .max_h(380.0)
        .scroll(ScrollSpec::default())
        .gap(8.0);
    for item in items {
        stack = stack.child(item);
    }
    Some(stack)
}

/// What a shell command waiting for approval does, from shlens: the summary, the numbered
/// steps, and the files it writes or deletes (resolved against the directory it runs in).
/// Nothing for a single command shlens has no description for (`cargo test`): that would only
/// repeat it.
fn shell_explanation(k: &Kit, command: &str, cwd: Option<&str>) -> El {
    // Relative paths read better in the steps; the file lists say exactly where.
    let flow = agentpool_core::shell::explain(command, None);
    let files = agentpool_core::shell::explain(command, cwd);
    let mut out = col().key("perm-shell").w_full().gap(6.0);
    if !flow.is_informative() {
        return out;
    }
    let mono = rune::TextStyle {
        size: k.ty.small.size,
        line_height: k.ty.small.line_height,
        ..k.ty.mono
    };
    out = out
        .child(
            row()
                .gap(6.0)
                .wrap()
                .child(text("Runs").font(k.ty.small_medium).color(k.c.text_muted))
                .child(text(flow.summary.clone()).font(k.ty.small).color(k.c.text_base)),
        )
        .child(
            el().key("perm-shell-tree")
                .w_full()
                .px(10.0)
                .py(8.0)
                .radius(k.radius.md)
                .fill(k.c.bg_deep)
                .child(
                    text(flow.tree.trim_end().to_string())
                        .font(mono)
                        .color(k.c.text_base)
                        .wrap(),
                ),
        );
    for (verb, list, color) in [
        ("Deletes", &files.files_deleted, k.c.danger.fg),
        ("Writes", &files.files_written, k.c.text_base),
    ] {
        if list.is_empty() {
            continue;
        }
        out = out.child(
            row()
                .key(format!("perm-shell-{}", verb.to_lowercase()))
                .gap(6.0)
                .wrap()
                .child(text(verb).font(k.ty.small_medium).color(k.c.text_muted))
                .child(text(list.join(", ")).font(mono).color(color)),
        );
    }
    if !flow.complete {
        out = out.child(
            text("Parts of this command could not be parsed: read it before approving.")
                .font(k.ty.small)
                .color(k.c.warning.fg),
        );
    }
    out
}

