//! Interactive workspace overlays: errors, agent stderr tail, auth cards, permission prompts,
//! structured elicitation forms, queued follow-up messages, and the plan pill above the composer.

use agentpool_core::services::agent::{
    AuthMethodKindUi, BackgroundWorkUi, ConnectionStatus, ElicitationDecision,
    ElicitationFieldKind, ElicitationModeUi, PermissionDecision, PlanContentUi, PlanItemStatus,
};
use rune::{Cursor, El, ScrollSpec, col, el, icon, row, spacer, text};
use rune_kit::{
    Button, ButtonVariant, Callout, Collapsible, ControlSize, IconButton, IconButtonVariant, Kit,
    Spinner, Switch, TextField,
};
use rune_theme_opencode::icons;

use crate::state::{AppState, PaneTarget};

pub fn render_overlays_stack(s: &AppState, target: &PaneTarget, k: &Kit) -> Option<El> {
    let mut items: Vec<El> = Vec::new();

    let conn = target.connection(s);
    let session = target.session(s);
    let thread = target.thread(s);

    if let Some(err) = &conn.last_error {
        let t_close = target.clone();
        let mut callout = Callout::danger()
            .title("Agent error")
            .description(err.clone())
            .on_close(move |app: &mut AppState| {
                let c = t_close.connection_mut(app);
                c.last_error = None;
                c.failed_prompt = None;
            });
        if conn.failed_prompt.is_some() && conn.is_connected() {
            let t_retry = target.clone();
            callout = callout.action(
                Button::new("Retry prompt")
                    .variant(ButtonVariant::Outline)
                    .control_size(ControlSize::Regular)
                    .on_press(move |app: &mut AppState| app.retry_failed_prompt_for(&t_retry))
                    .build(k)
                    .key(target.key("overlay-retry-prompt")),
            );
        } else if conn.last_connect_target.is_some() && !conn.is_connected() {
            let cid = target.connection_id;
            callout = callout.action(
                Button::new("Reconnect")
                    .variant(ButtonVariant::Outline)
                    .control_size(ControlSize::Regular)
                    .on_press(move |app: &mut AppState| app.reconnect_connection(cid))
                    .build(k),
            );
        }
        items.push(
            el().key(target.key("overlay-error"))
                .w_full()
                .child(callout.build(k)),
        );
    }

    if conn.last_error.is_some() && !conn.stderr_tail.is_empty() {
        let lines = conn
            .stderr_tail
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        let t_stderr = target.clone();
        let stderr = Collapsible::new(
            format!("Agent stderr ({} lines)", conn.stderr_tail.len()),
            session.stderr_expanded,
        )
        .on_toggle(move |app: &mut AppState| {
            let sess = t_stderr.session_mut(app);
            sess.stderr_expanded = !sess.stderr_expanded;
        })
        .child(
            el().key(target.key("stderr-box"))
                .w_full()
                .max_h(120.0)
                .scroll(ScrollSpec::default())
                .padding(8.0)
                .radius(k.radius.sm)
                .fill(k.c.bg_deep)
                .child(text(lines).font(k.ty.mono).color(k.c.text_muted)),
        )
        .build(k);
        items.push(
            el().key(target.key("overlay-stderr"))
                .w_full()
                .child(stderr),
        );
    }

    // Authentication card
    if let ConnectionStatus::AuthRequired {
        agent_name,
        methods,
        ..
    } = &conn.status
    {
        let mut method_row = row().key(target.key("auth-methods")).gap(8.0).flex_wrap();
        for (ix, m) in methods.iter().enumerate() {
            let t_auth = target.clone();
            let btn = match &m.kind {
                AuthMethodKindUi::Agent => {
                    let id = m.method_id.clone();
                    let name = m.name.clone();
                    Button::new(m.name.clone())
                        .variant(ButtonVariant::Contrast)
                        .control_size(ControlSize::Regular)
                        .on_press(move |app: &mut AppState| {
                            app.authenticate_method_for(&t_auth, id.clone(), name.clone())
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
                            app.launch_terminal_auth_for(
                                &t_auth,
                                cmd.clone(),
                                args.clone(),
                                env.clone(),
                            )
                        })
                        .build(k)
                }
            };
            method_row = method_row.child(el().key(target.key(&format!("auth-m-{ix}"))).child(btn));
        }

        let card = Callout::warning()
            .title(format!("Sign in required for {agent_name}"))
            .description("Select an authentication method advertised by the ACP v2 agent.")
            .child(method_row)
            .build(k);
        items.push(el().key(target.key("overlay-auth")).w_full().child(card));
    }

    // Pending permission approval bar
    if let Some(perm) = thread.pending_permissions().first() {
        let req_id = perm.request_id;
        let mut opts = row().key(target.key("perm-options")).gap(6.0).flex_wrap();
        for (ix, opt) in perm.options.iter().enumerate() {
            let opt_id = opt.option_id.clone();
            let t_perm = target.clone();
            let variant = if !opt.is_allow {
                ButtonVariant::Danger
            } else if ix == 0 {
                ButtonVariant::Contrast
            } else {
                ButtonVariant::Outline
            };
            opts = opts.child(
                el().key(target.key(&format!("perm-opt-{ix}"))).child(
                    Button::new(opt.name.clone())
                        .variant(variant)
                        .control_size(ControlSize::Regular)
                        .on_press(move |app: &mut AppState| {
                            app.respond_permission_for(
                                &t_perm,
                                req_id,
                                PermissionDecision::Selected(opt_id.clone()),
                            );
                        })
                        .build(k),
                ),
            );
        }
        let t_cancel = target.clone();
        opts = opts.child(
            Button::new("Cancel")
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Regular)
                .on_press(move |app: &mut AppState| {
                    app.respond_permission_for(&t_cancel, req_id, PermissionDecision::Cancelled);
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
        if let Some((command, cwd)) =
            agentpool_core::shell::permission_command(perm, &session.thread)
        {
            card = card.child(shell_explanation(target, k, &command, cwd.as_deref()));
        }
        let card = card.child(opts).build(k);
        items.push(
            el().key(target.key("overlay-permission"))
                .w_full()
                .child(card),
        );
    }

    // Pending elicitation form / URL card
    if let Some(elicit) = thread.pending_elicitations().first() {
        let req_id = elicit.request_id;
        let mut form_body = col().key(target.key("elicit-body")).w_full().gap(8.0);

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
                            let t_cb = target.clone();
                            Switch::new(checked)
                                .label(label)
                                .on_toggle(move |app: &mut AppState| {
                                    let entry = t_cb
                                        .session_mut(app)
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
                            let mut pills = row()
                                .key(target.key(&format!("el-ss-{ix}")))
                                .gap(6.0)
                                .flex_wrap();
                            for (oix, opt) in options.iter().enumerate() {
                                let is_sel = selected.as_deref() == Some(opt.value.as_str());
                                let val = opt.value.clone();
                                let n = fname.clone();
                                let t_cb = target.clone();
                                pills = pills.child(
                                    el().key(target.key(&format!("el-sso-{ix}-{oix}"))).child(
                                        Button::new(opt.label.clone())
                                            .variant(if is_sel {
                                                ButtonVariant::Contrast
                                            } else {
                                                ButtonVariant::Outline
                                            })
                                            .control_size(ControlSize::Regular)
                                            .on_press(move |app: &mut AppState| {
                                                t_cb.session_mut(app)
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
                            let mut pills = row()
                                .key(target.key(&format!("el-ms-{ix}")))
                                .gap(6.0)
                                .flex_wrap();
                            for (oix, opt) in options.iter().enumerate() {
                                let is_sel = selected.contains(&opt.value);
                                let val = opt.value.clone();
                                let n = fname.clone();
                                let t_cb = target.clone();
                                pills = pills.child(
                                    el().key(target.key(&format!("el-mso-{ix}-{oix}"))).child(
                                        Button::new(opt.label.clone())
                                            .variant(if is_sel {
                                                ButtonVariant::Contrast
                                            } else {
                                                ButtonVariant::Outline
                                            })
                                            .control_size(ControlSize::Regular)
                                            .on_press(move |app: &mut AppState| {
                                                let list = t_cb
                                                    .session_mut(app)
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
                            let t_cb = target.clone();
                            TextField::new(label, edit)
                                .placeholder(field.description.clone().unwrap_or_default())
                                .on_edit_opt(move |app: &mut AppState| {
                                    t_cb.session_mut(app).elicitation_texts.get_mut(&n)
                                })
                                .build(k)
                        }
                    };
                    form_body = form_body.child(
                        el().key(target.key(&format!("el-field-{ix}")))
                            .w_full()
                            .child(field_el),
                    );
                }
            }
        }

        if let Some(err) = &session.elicitation_error {
            form_body = form_body.child(text(err.clone()).font(k.ty.small).color(k.c.danger.fg));
        }

        let t_sub = target.clone();
        let t_dec = target.clone();
        let t_can = target.clone();
        let actions = row()
            .key(target.key("elicit-actions"))
            .gap(6.0)
            .child(
                Button::new("Submit")
                    .variant(ButtonVariant::Contrast)
                    .control_size(ControlSize::Regular)
                    .on_press(move |app: &mut AppState| app.submit_elicitation_for(&t_sub, req_id))
                    .build(k),
            )
            .child(
                Button::new("Decline")
                    .variant(ButtonVariant::Outline)
                    .control_size(ControlSize::Regular)
                    .on_press(move |app: &mut AppState| {
                        app.respond_elicitation_for(&t_dec, req_id, ElicitationDecision::Decline)
                    })
                    .build(k),
            )
            .child(
                Button::new("Cancel")
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Regular)
                    .on_press(move |app: &mut AppState| {
                        app.respond_elicitation_for(&t_can, req_id, ElicitationDecision::Cancel)
                    })
                    .build(k),
            );
        form_body = form_body.child(actions);

        let card = Callout::info()
            .title(format!("Input requested: {}", elicit.message))
            .child(form_body)
            .build(k);
        items.push(
            el().key(target.key("overlay-elicitation"))
                .w_full()
                .child(card),
        );
    }

    // Queued follow-up messages bar
    if !session.message_queue.is_empty() {
        let mut q_col = col()
            .key(target.key("overlay-queue"))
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
            let t_steer = target.clone();
            let t_rm = target.clone();
            q_col = q_col.child(
                row()
                    .key(target.key(&format!("queue-item-{ix}")))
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
                            .on_press(move |app: &mut AppState| {
                                app.steer_queued_message_for(&t_steer, qid)
                            })
                            .build(k),
                    )
                    .child(
                        Button::new("Remove")
                            .variant(ButtonVariant::GhostMuted)
                            .control_size(ControlSize::Regular)
                            .on_press(move |app: &mut AppState| {
                                app.remove_queued_message_for(&t_rm, qid)
                            })
                            .build(k),
                    ),
            );
        }
        items.push(q_col);
    }

    let bg_work = background_work_strip(s, target, k);
    let plan = plan_dock(s, target, k);
    if items.is_empty() && bg_work.is_none() && plan.is_none() {
        return None;
    }

    let mut out = col().key(target.key("overlays")).w_full().gap(8.0);
    if !items.is_empty() {
        let mut stack = col()
            .key(target.key("overlays-stack"))
            .w_full()
            .max_h(380.0)
            .scroll(ScrollSpec::default())
            .gap(8.0);
        for item in items {
            stack = stack.child(item);
        }
        out = out.child(stack);
    }
    if let Some(bg_work) = bg_work {
        out = out.child(bg_work);
    }
    if let Some(plan) = plan {
        out = out.child(plan);
    }
    Some(out)
}

/// `command` with its control and text direction characters as escapes: they could make it look
/// like another command.
fn show_hidden_chars(command: &str) -> String {
    let mut out = String::with_capacity(command.len());
    for c in command.chars() {
        let hidden = (c.is_control() && !matches!(c, '\n' | '\t'))
            || matches!(c, '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}');
        if hidden {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

/// A shell command waiting for approval as it will run, and what it does, from shlens: the
/// summary, the numbered steps, and the files it writes or deletes (resolved against the
/// directory it runs in). Only the command if shlens has no description for it (`cargo test`).
fn shell_explanation(target: &PaneTarget, k: &Kit, command: &str, cwd: Option<&str>) -> El {
    // Relative paths read better in the steps; the file lists say exactly where.
    let flow = agentpool_core::shell::explain(command, None);
    let files = agentpool_core::shell::explain(command, cwd);
    let mono = rune::TextStyle {
        size: k.ty.small.size,
        line_height: k.ty.small.line_height,
        ..k.ty.mono
    };
    let mut out = col()
        .key(target.key("perm-shell"))
        .w_full()
        .gap(6.0)
        .child(
            text("Command")
                .font(k.ty.small_medium)
                .color(k.c.text_muted),
        )
        .child(
            text(show_hidden_chars(command))
                .key(target.key("perm-shell-command"))
                .font(mono)
                .color(k.c.text_base)
                .wrap(),
        );
    if !flow.is_informative() {
        return out;
    }
    out = out
        .child(
            row()
                .gap(6.0)
                .flex_wrap()
                .child(text("Runs").font(k.ty.small_medium).color(k.c.text_muted))
                .child(
                    text(flow.summary.clone())
                        .font(k.ty.small)
                        .color(k.c.text_base),
                ),
        )
        .child(
            el().key(target.key("perm-shell-tree"))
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
    // Whole paths, then filtered deletions inside folders ("`*.png` files under …").
    let deletes: Vec<String> = files
        .files_deleted
        .iter()
        .chain(&files.files_deleted_matching)
        .cloned()
        .collect();
    for (verb, list, color) in [
        ("Deletes", &deletes, k.c.danger.fg),
        ("Writes", &files.files_written, k.c.text_base),
    ] {
        if list.is_empty() {
            continue;
        }
        out = out.child(
            row()
                .key(target.key(&format!("perm-shell-{}", verb.to_lowercase())))
                .gap(6.0)
                .flex_wrap()
                .child(text(verb).font(k.ty.small_medium).color(k.c.text_muted))
                .child(text(list.join(", ")).font(k.ty.small).color(color).wrap()),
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

fn truncate_chip_label(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() > max_chars {
        format!(
            "{}…",
            trimmed
                .chars()
                .take(max_chars.saturating_sub(1))
                .collect::<String>()
        )
    } else {
        trimmed.to_string()
    }
}

/// Compact strip above the composer listing active background work reported in
/// `state_update.background` (terminals, tool calls, detached subagents, or custom items).
fn background_work_strip(s: &AppState, target: &PaneTarget, k: &Kit) -> Option<El> {
    let thread = target.thread(s);
    let items = thread.background_work();
    if items.is_empty() {
        return None;
    }
    let header_text = if items.len() == 1 {
        "Background".to_string()
    } else {
        format!("Background ({})", items.len())
    };
    let mut strip = row()
        .key(target.key("background-work-strip"))
        .w_full()
        .gap(6.0)
        .flex_wrap()
        .center_y()
        .child(
            row()
                .key(target.key("background-work-head"))
                .gap(5.0)
                .center_y()
                .pl(2.0)
                .child(Spinner::new().size(11.0).color(k.c.icon_accent).build(k))
                .child(
                    text(header_text)
                        .font(k.ty.small_medium)
                        .color(k.c.text_muted),
                ),
        );

    for (ix, item) in items.iter().enumerate() {
        let pill_key = target.key(&format!("bg-work-{ix}"));
        let stop_key = target.key(&format!("bg-work-stop-{ix}"));
        let pill = match item {
            BackgroundWorkUi::Terminal { terminal_id } => {
                let term = thread.terminal(terminal_id);
                let raw_label = term
                    .and_then(|t| t.command.as_deref())
                    .filter(|c| !c.trim().is_empty())
                    .unwrap_or(terminal_id.as_str());
                let label = truncate_chip_label(raw_label, 36);
                let cancellable = term.is_some_and(|t| t.cancellable);
                let mut chip = row()
                    .key(pill_key)
                    .h(24.0)
                    .pl(8.0)
                    .pr(if cancellable { 3.0 } else { 8.0 })
                    .gap(5.0)
                    .center_y()
                    .radius(12.0)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_muted)
                    .child(icon(&icons::TERMINAL, 11.0).color(k.c.icon_muted))
                    .child(text(label).font(k.ty.small).color(k.c.text_base));
                if cancellable {
                    let t_stop = target.clone();
                    let tid = terminal_id.clone();
                    chip = chip.child(
                        IconButton::new(&icons::STOP)
                            .variant(IconButtonVariant::GhostMuted)
                            .control_size(ControlSize::Small)
                            .label(format!("Stop background terminal {terminal_id}"))
                            .help("Stop background terminal")
                            .on_press(move |app: &mut AppState| {
                                app.cancel_terminal_for(&t_stop, tid.clone());
                            })
                            .build(k)
                            .key(stop_key),
                    );
                }
                chip
            }
            BackgroundWorkUi::ToolCall { tool_call_id } => {
                let tc = thread.tool_call(tool_call_id);
                let raw_label = tc
                    .map(|t| t.title.as_str())
                    .filter(|c| !c.trim().is_empty())
                    .unwrap_or(tool_call_id.as_str());
                let label = truncate_chip_label(raw_label, 36);
                let cancellable = tc.is_some_and(|t| t.cancellable);
                let mut chip = row()
                    .key(pill_key)
                    .h(24.0)
                    .pl(8.0)
                    .pr(if cancellable { 3.0 } else { 8.0 })
                    .gap(5.0)
                    .center_y()
                    .radius(12.0)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_muted)
                    .child(icon(&icons::CONSOLE, 11.0).color(k.c.icon_muted))
                    .child(text(label).font(k.ty.small).color(k.c.text_base));
                if cancellable {
                    let t_stop = target.clone();
                    let tcid = tool_call_id.clone();
                    chip = chip.child(
                        IconButton::new(&icons::STOP)
                            .variant(IconButtonVariant::GhostMuted)
                            .control_size(ControlSize::Small)
                            .label(format!("Stop background tool call {tool_call_id}"))
                            .help("Cancel background tool call")
                            .on_press(move |app: &mut AppState| {
                                app.cancel_tool_call_for(&t_stop, tcid.clone());
                            })
                            .build(k)
                            .key(stop_key),
                    );
                }
                chip
            }
            BackgroundWorkUi::Subagent { session_id } => {
                let sub = thread.subagents().get(session_id);
                let raw_label = sub
                    .map(|st| st.subagent_display_title())
                    .filter(|c| !c.trim().is_empty())
                    .unwrap_or_else(|| session_id.clone());
                let label = truncate_chip_label(&raw_label, 36);
                let cancellable = sub.is_some_and(|st| st.can_cancel());
                let t_open = target.clone();
                let open_sid = session_id.clone();
                let open_btn = row()
                    .key(target.key(&format!("bg-work-open-{ix}")))
                    .role("button")
                    .label(format!("Inspect background subagent {raw_label}"))
                    .gap(5.0)
                    .center_y()
                    .cursor(Cursor::Pointer)
                    .child(icon(&icons::BRANCH, 11.0).color(k.c.icon_muted))
                    .child(text(label).font(k.ty.small).color(k.c.text_base))
                    .on_press(move |app: &mut AppState| {
                        app.inspect_subagent_for(&t_open, Some(open_sid.clone()));
                    });
                let mut chip = row()
                    .key(pill_key)
                    .h(24.0)
                    .pl(8.0)
                    .pr(if cancellable { 3.0 } else { 8.0 })
                    .gap(4.0)
                    .center_y()
                    .radius(12.0)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_muted)
                    .hover_fill(k.c.hover)
                    .child(open_btn);
                if cancellable {
                    let t_stop = target.clone();
                    let sid = session_id.clone();
                    chip = chip.child(
                        IconButton::new(&icons::STOP)
                            .variant(IconButtonVariant::GhostMuted)
                            .control_size(ControlSize::Small)
                            .label(format!("Cancel background subagent {session_id}"))
                            .help("Cancel background subagent")
                            .on_press(move |app: &mut AppState| {
                                app.cancel_subagent_for(&t_stop, sid.clone());
                            })
                            .build(k)
                            .key(stop_key),
                    );
                }
                chip
            }
            BackgroundWorkUi::Other { kind } => {
                let raw_label = if kind.trim().is_empty() {
                    "Background task"
                } else {
                    kind.as_str()
                };
                let label = truncate_chip_label(raw_label, 36);
                row()
                    .key(pill_key)
                    .h(24.0)
                    .px(8.0)
                    .gap(5.0)
                    .center_y()
                    .radius(12.0)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_muted)
                    .child(icon(&icons::OUTLINE_DOTS, 11.0).color(k.c.icon_muted))
                    .child(text(label).font(k.ty.small).color(k.c.text_muted))
            }
        };
        strip = strip.child(pill);
    }

    Some(strip)
}

/// The plan at a glance for the collapsed pill: progress ("Plan 1/3"), the item in hand and its
/// status, and how many more items are in progress besides it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlanSummary {
    pub label: String,
    pub current: String,
    pub status: Option<PlanItemStatus>,
    pub more_active: usize,
}

/// The item in hand is the first in progress, else the next pending one, else the last done one
/// (as opencode's todo pill picks it). A Markdown plan shows its first line.
pub(crate) fn plan_summary(content: &PlanContentUi) -> Option<PlanSummary> {
    match content {
        PlanContentUi::Items(items) => {
            let done = items
                .iter()
                .filter(|i| i.status == PlanItemStatus::Completed)
                .count();
            let active = items
                .iter()
                .filter(|i| i.status == PlanItemStatus::InProgress)
                .count();
            let current = items
                .iter()
                .find(|i| i.status == PlanItemStatus::InProgress)
                .or_else(|| items.iter().find(|i| i.status == PlanItemStatus::Pending))
                .or_else(|| {
                    items
                        .iter()
                        .rev()
                        .find(|i| i.status == PlanItemStatus::Completed)
                })
                .or(items.first())?;
            Some(PlanSummary {
                label: format!("Plan {done}/{}", items.len()),
                current: current.content.clone(),
                status: Some(current.status.clone()),
                more_active: active.saturating_sub(1),
            })
        }
        PlanContentUi::Markdown { content, .. } => {
            let line = content
                .lines()
                .map(|l| l.trim().trim_start_matches(['#', '-', '*', '>']).trim())
                .find(|l| !l.is_empty())?;
            Some(PlanSummary {
                label: "Plan".into(),
                current: line.to_string(),
                status: None,
                more_active: 0,
            })
        }
    }
}

/// The agent's plan above the composer: a one-line pill with its progress and the item in hand,
/// which opens the whole checklist right above it. Collapsed it takes one row, so the plan never
/// covers the transcript unless asked to.
fn plan_dock(s: &AppState, target: &PaneTarget, k: &Kit) -> Option<El> {
    let session = target.session(s);
    let plan = target.thread(s).plans().first()?;
    let summary = plan_summary(&plan.content)?;
    let open = session.plan_expanded;
    let mut dock = col().key(target.key("plan-dock")).w_full().gap(6.0);
    if open {
        dock = dock.child(plan_panel(target, k, &plan.content));
    }
    Some(
        dock.child(
            row()
                .key(target.key("plan-pill-row"))
                .w_full()
                .child(plan_pill(target, k, &summary, open)),
        ),
    )
}

fn plan_pill(target: &PaneTarget, k: &Kit, summary: &PlanSummary, open: bool) -> El {
    let t_toggle = target.clone();
    let mut pill = row()
        .key(target.key("plan-pill"))
        .role("button")
        .label(format!("{} · {}", summary.label, summary.current))
        .expanded(open)
        .h(26.0)
        .pl(8.0)
        .pr(10.0)
        .gap(6.0)
        .center_y()
        .radius(13.0)
        .min_w(0.0)
        .max_w(560.0)
        .shrink()
        .fill(if open { k.c.layer_02 } else { k.c.layer_01 })
        .border(1.0, k.c.border_muted)
        .hover(k.c.hover)
        .press(k.c.pressed)
        .cursor(Cursor::Pointer)
        .child(status_mark(k, summary.status.as_ref()))
        .child(
            text(summary.label.clone())
                .key(target.key("plan-pill-label"))
                .font(k.ty.small_medium)
                .color(k.c.text_muted),
        )
        .child(text("·").font(k.ty.small).color(k.c.text_faint))
        .child(
            el().min_w(0.0).shrink().child(
                text(summary.current.clone())
                    .key(target.key("plan-pill-current"))
                    .font(k.ty.small)
                    .color(k.c.text_base)
                    .truncate(),
            ),
        );
    if summary.more_active > 0 {
        pill = pill.child(
            text(format!("+{}", summary.more_active))
                .font(k.ty.small)
                .color(k.c.text_faint),
        );
    }
    pill.child(
        icon(
            if open {
                &icons::CHEVRON_DOWN
            } else {
                &icons::CHEVRON_RIGHT
            },
            12.0,
        )
        .color(k.c.icon_faint),
    )
    .on_press(move |app: &mut AppState| {
        let sess = t_toggle.session_mut(app);
        sess.plan_expanded = !sess.plan_expanded;
    })
}

/// The whole checklist: one quiet row per item, a status mark instead of a badge, the item in
/// hand lit, finished ones faint and struck through.
fn plan_panel(target: &PaneTarget, k: &Kit, content: &PlanContentUi) -> El {
    let line_h = if k.ty.small.line_height > 0.0 {
        k.ty.small.line_height
    } else {
        k.ty.small.size * 1.25
    };
    let mut list = col()
        .key(target.key("plan-items"))
        .w_full()
        .gap(1.0)
        .padding(4.0);
    match content {
        PlanContentUi::Items(items) => {
            for (ix, item) in items.iter().enumerate() {
                let active = item.status == PlanItemStatus::InProgress;
                let finished = matches!(
                    item.status,
                    PlanItemStatus::Completed | PlanItemStatus::Cancelled
                );
                let color = if active {
                    k.c.text_base
                } else if finished {
                    k.c.text_faint
                } else {
                    k.c.text_muted
                };
                let mut words = text(item.content.clone())
                    .font(k.ty.small)
                    .color(color)
                    .wrap()
                    .w_full();
                if finished {
                    words = words.strike(0, item.content.len(), None);
                }
                let mut line = row()
                    .key(target.key(&format!("plan-item-{ix}")))
                    .w_full()
                    .gap(8.0)
                    .px(8.0)
                    .py(3.0)
                    .radius(k.radius.sm)
                    .child(
                        el().h(line_h)
                            .center()
                            .child(status_mark(k, Some(&item.status))),
                    )
                    .child(el().grow(1.0).shrink().min_w(0.0).child(words));
                if active {
                    line = line.fill(k.c.hover);
                }
                list = list.child(line);
            }
        }
        PlanContentUi::Markdown { content, .. } => {
            list = list.child(
                el().w_full().px(8.0).py(3.0).child(
                    text(content.clone())
                        .font(k.ty.small)
                        .color(k.c.text_base)
                        .wrap()
                        .w_full(),
                ),
            );
        }
    }
    col()
        .key(target.key("plan-panel"))
        .role("list")
        .label("Plan")
        .w_full()
        .max_w(560.0)
        .max_h(240.0)
        .scroll(ScrollSpec::default())
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .child(list)
}

/// A plan item's status as a 12pt mark: an empty ring (pending), a ring with a dot (in
/// progress), a check (done), a struck circle (cancelled), the checklist glyph for a Markdown
/// plan.
fn status_mark(k: &Kit, status: Option<&PlanItemStatus>) -> El {
    let ring = |color| el().w(10.0).h(10.0).radius(5.0).border(1.0, color).center();
    let mark = match status {
        Some(PlanItemStatus::Completed) => icon(&icons::CIRCLE_CHECK, 12.0).color(k.c.success.icon),
        Some(PlanItemStatus::Cancelled) => {
            icon(&icons::CIRCLE_BAN_SIGN, 12.0).color(k.c.icon_faint)
        }
        Some(PlanItemStatus::InProgress) => {
            ring(k.c.icon_accent).child(el().w(4.0).h(4.0).radius(2.0).fill(k.c.icon_accent))
        }
        Some(PlanItemStatus::Pending | PlanItemStatus::Other(_)) => ring(k.c.icon_faint),
        None => icon(&icons::CHECKLIST, 12.0).color(k.c.icon_muted),
    };
    el().w(12.0).h(12.0).center().child(mark)
}

#[cfg(test)]
mod tests {
    use agentpool_core::services::agent::{PlanContentUi, PlanItemStatus, PlanItemUi};
    use rune::{Env, Runtime};

    use super::plan_summary;
    use crate::{demo, state::AppState, ui};

    fn make_runtime(scene: fn(&mut AppState)) -> Runtime<AppState> {
        let mut s = AppState::init();
        scene(&mut s);
        let env = Env {
            system_dark: true,
            scale: 1.0,
        };
        let mut rt = Runtime::new(s, ui::view, (1320.0, 860.0), env);
        rt.frame(0.0);
        rt
    }

    fn settle(rt: &mut Runtime<AppState>) {
        for _ in 0..40 {
            rt.frame(1.0 / 30.0);
        }
    }

    /// Press where `key` is drawn (`Runtime::click` settles everything, which can move a
    /// stick-bottom viewport under the pointer in the headless harness).
    fn press(rt: &mut Runtime<AppState>, key: &str) {
        let ([x, y, w, h], _) = rt.presented(key).unwrap_or_else(|| panic!("{key} drawn"));
        let (px, py) = (x + w.min(40.0) / 2.0, y + h / 2.0);
        rt.pointer_move(px, py);
        rt.pointer_down(px, py);
        rt.pointer_up(px, py);
        settle(rt);
    }

    fn item(content: &str, status: PlanItemStatus) -> PlanItemUi {
        PlanItemUi {
            content: content.into(),
            status,
            priority: "medium".into(),
        }
    }

    #[test]
    fn a_command_waiting_for_approval_shows_its_hidden_characters() {
        let plain = "printf 'a\tb' &&\n  ls ä 🙂";
        assert_eq!(super::show_hidden_chars(plain), plain);
        assert_eq!(
            super::show_hidden_chars("ls\r\u{202e}x\u{200b}\u{1b}"),
            r"ls\u{d}\u{202e}x\u{200b}\u{1b}"
        );
    }

    #[test]
    fn plan_summary_counts_done_items_and_picks_the_item_in_hand() {
        use PlanItemStatus::*;
        let plan = PlanContentUi::Items(vec![
            item("a", Completed),
            item("b", InProgress),
            item("c", InProgress),
            item("d", Pending),
        ]);
        let s = plan_summary(&plan).unwrap();
        assert_eq!(s.label, "Plan 1/4");
        assert_eq!(s.current, "b");
        assert_eq!(s.status, Some(InProgress));
        assert_eq!(s.more_active, 1);

        let next = plan_summary(&PlanContentUi::Items(vec![
            item("a", Completed),
            item("b", Pending),
        ]));
        assert_eq!(next.unwrap().current, "b");
        let all_done = plan_summary(&PlanContentUi::Items(vec![
            item("a", Completed),
            item("b", Completed),
        ]));
        let all_done = all_done.unwrap();
        assert_eq!(
            (all_done.label.as_str(), all_done.current.as_str()),
            ("Plan 2/2", "b")
        );
        assert!(plan_summary(&PlanContentUi::Items(Vec::new())).is_none());

        let md = PlanContentUi::Markdown {
            content: "\n## Migrate the settings store\n- step one\n".into(),
            path: None,
        };
        let md = plan_summary(&md).unwrap();
        assert_eq!(
            (md.label.as_str(), md.current.as_str()),
            ("Plan", "Migrate the settings store")
        );
        assert_eq!(md.status, None);
    }

    #[test]
    fn plan_pill_shows_progress_and_opens_the_checklist_on_click() {
        let mut rt = make_runtime(demo::scene_full);
        settle(&mut rt);
        assert!(rt.presented("plan-pill").is_some());
        assert!(rt.presented("plan-panel").is_none(), "collapsed by default");
        assert!(rt.presented("plan-item-0").is_none());
        let a11y = rt.a11y_json();
        assert!(
            a11y.contains("Plan 1/3 · Wire Rune frontend with rune-kit + OpenCode theme"),
            "pill label missing from {a11y}"
        );

        press(&mut rt, "plan-pill");
        assert!(rt.state.active_session().plan_expanded);
        let ([_, panel_y, _, panel_h], _) = rt.presented("plan-panel").expect("checklist open");
        let ([_, pill_y, _, _], _) = rt.presented("plan-pill").expect("pill still drawn");
        assert!(
            panel_y + panel_h <= pill_y,
            "checklist opens above the pill"
        );
        for ix in 0..3 {
            assert!(rt.presented(&format!("plan-item-{ix}")).is_some());
        }

        press(&mut rt, "plan-pill");
        assert!(!rt.state.active_session().plan_expanded);
        assert!(rt.presented("plan-panel").is_none());
        assert!(rt.presented("plan-pill").is_some());
    }

    #[test]
    fn plan_open_scene_shows_the_checklist_above_the_composer() {
        let mut rt = make_runtime(demo::scene_plan_open);
        settle(&mut rt);
        let ([_, panel_y, _, panel_h], _) = rt.presented("plan-panel").expect("checklist open");
        let ([_, composer_y, _, _], _) = rt.presented("composer-box").expect("composer drawn");
        assert!(panel_y + panel_h < composer_y);
    }

    #[test]
    fn background_work_strip_renders_items_and_dispatches_cancel_and_inspect() {
        use agentpool_core::services::agent::{
            AgentEvent, AgentRequest, BackgroundWorkUi, FieldPatch, SessionActivity,
        };

        let mut rt = make_runtime(demo::scene_full);
        let (req_tx, req_rx) = async_channel::unbounded();
        let sid = rt
            .state
            .active_session()
            .thread
            .session_id()
            .unwrap()
            .to_string();

        rt.update(move |s, _| {
            s.connection_mut(1).unwrap().request_tx = req_tx;
            s.handle_agent_events_for(
                1,
                vec![
                    AgentEvent::SessionEvent {
                        session_id: sid.clone(),
                        event: Box::new(AgentEvent::TerminalUpdated {
                            terminal_id: "term-bg".into(),
                            command: FieldPatch::Set("cargo watch -x test".into()),
                            cwd: FieldPatch::Unchanged,
                            output: FieldPatch::Unchanged,
                            exit_status: FieldPatch::Unchanged,
                            size: FieldPatch::Unchanged,
                            cancellable: FieldPatch::Set(true),
                        }),
                    },
                    AgentEvent::SessionEvent {
                        session_id: sid.clone(),
                        event: Box::new(AgentEvent::ToolCallUpdate {
                            id: "tc-bg".into(),
                            title: FieldPatch::Set("File watcher".into()),
                            name: None,
                            kind: FieldPatch::Set("other".into()),
                            status: FieldPatch::Set("in_progress".into()),
                            blocks: FieldPatch::Unchanged,
                            locations: FieldPatch::Unchanged,
                            raw_input: FieldPatch::Unchanged,
                            raw_output: FieldPatch::Unchanged,
                            cancellable: FieldPatch::Set(true),
                        }),
                    },
                    AgentEvent::SessionEvent {
                        session_id: sid.clone(),
                        event: Box::new(AgentEvent::SubagentUpdated {
                            parent_session_id: sid.clone(),
                            session_id: "sub-bg".into(),
                            title: FieldPatch::Set("Background linter".into()),
                            description: FieldPatch::Unchanged,
                            state: FieldPatch::Set(SessionActivity::Running),
                            cwd: FieldPatch::Unchanged,
                            cancellable: FieldPatch::Set(true),
                        }),
                    },
                    AgentEvent::SessionEvent {
                        session_id: sid,
                        event: Box::new(AgentEvent::BackgroundWorkUpdated(vec![
                            BackgroundWorkUi::Terminal {
                                terminal_id: "term-bg".into(),
                            },
                            BackgroundWorkUi::ToolCall {
                                tool_call_id: "tc-bg".into(),
                            },
                            BackgroundWorkUi::Subagent {
                                session_id: "sub-bg".into(),
                            },
                            BackgroundWorkUi::Other {
                                kind: "_cron_job".into(),
                            },
                        ])),
                    },
                ],
            );
        });
        settle(&mut rt);

        assert!(rt.presented("background-work-strip").is_some());
        for ix in 0..4 {
            assert!(rt.presented(&format!("bg-work-{ix}")).is_some());
        }

        // Stop background terminal -> CancelTerminal
        press(&mut rt, "bg-work-stop-0");
        assert!(matches!(
            req_rx.try_recv().expect("CancelTerminal"),
            AgentRequest::CancelTerminal { ref terminal_id, .. } if terminal_id == "term-bg"
        ));

        // Stop background tool call -> CancelToolCall
        press(&mut rt, "bg-work-stop-1");
        assert!(matches!(
            req_rx.try_recv().expect("CancelToolCall"),
            AgentRequest::CancelToolCall { ref tool_call_id, .. } if tool_call_id == "tc-bg"
        ));

        // Stop background subagent -> CancelSubagent
        press(&mut rt, "bg-work-stop-2");
        assert!(matches!(
            req_rx.try_recv().expect("CancelSubagent"),
            AgentRequest::CancelSubagent { ref session_id } if session_id == "sub-bg"
        ));

        // Click background subagent pill -> navigates to subagent thread
        press(&mut rt, "bg-work-open-2");
        assert_eq!(
            rt.state.active_session().viewed_subagent_id.as_deref(),
            Some("sub-bg")
        );
    }
}
