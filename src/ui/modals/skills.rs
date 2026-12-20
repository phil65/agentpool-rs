use agentpool_core::thread::{InspectableSkillSource, merge_skills_for_inspector};
use rune::{El, ScrollSpec, col, row, text};
use rune_kit::{Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Dialog, Kit, TextInput};

use crate::state::AppState;

pub(super) fn render_skills_modal(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let conn = s.active_connection();
    let skills = merge_skills_for_inspector(
        conn.active_session().thread.available_commands(),
        &conn.local_skills,
    );
    let q = s.skills_search.text.trim().to_ascii_lowercase();

    let mut list = col().key("skills-list").w_full().gap(6.0);
    for (ix, sk) in skills.iter().enumerate() {
        let desc = sk.description.as_deref().unwrap_or("");
        if !q.is_empty()
            && !sk.name.to_ascii_lowercase().contains(&q)
            && !desc.to_ascii_lowercase().contains(&q)
        {
            continue;
        }
        let src_label = match sk.source {
            InspectableSkillSource::Agent => "Agent",
            InspectableSkillSource::LocalProject => "Project",
            InspectableSkillSource::LocalUser => "User",
        };
        let sk_name = sk.name.clone();
        let sk_path = sk.path.clone();
        let mut r = row()
            .key(format!("skill-row-{ix}"))
            .w_full()
            .min_w(0.0)
            .padding(8.0)
            .center_y()
            .gap(8.0)
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_muted)
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(2.0)
                    .child(
                        row()
                            .w_full()
                            .min_w(0.0)
                            .center_y()
                            .gap(6.0)
                            .child(
                                text(sk.name.clone())
                                    .font(k.ty.small_medium)
                                    .color(k.c.text_base)
                                    .truncate()
                                    .min_w(0.0),
                            )
                            .child(Badge::new(src_label).variant(BadgeVariant::Subtle).build(k)),
                    )
                    .child(
                        text(desc.to_string())
                            .font(k.ty.small)
                            .color(k.c.text_muted)
                            .truncate(),
                    ),
            )
            .child(
                Button::new("Attach")
                    .variant(ButtonVariant::Outline)
                    .control_size(ControlSize::Regular)
                    .on_press(move |app: &mut AppState| {
                        let list = &mut app.active_session_mut().selected_skills;
                        if !list.contains(&sk_name) {
                            list.push(sk_name.clone());
                        }
                        app.active_modal = None;
                    })
                    .build(k),
            );
        if let Some(path) = sk_path {
            r = r.child(
                Button::new("View")
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Regular)
                    .on_press(move |app: &mut AppState| {
                        app.open_file_in_tab(path.clone(), true);
                        app.active_modal = None;
                    })
                    .build(k),
            );
        }
        list = list.child(r);
    }

    Dialog::new("dialog-skills", "Agent Skills")
        .open(true)
        .width(600.0)
        .height(480.0)
        .body_scrollable(false)
        .click_outside(true)
        .on_close(|app: &mut AppState| app.active_modal = None)
        .child(
            col()
                .key("skills-body")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .gap(8.0)
                .child(
                    TextInput::new(&s.skills_search)
                        .width(None)
                        .placeholder("Filter skills…")
                        .on_edit(|app: &mut AppState| &mut app.skills_search)
                        .build(k),
                )
                .child(list.grow(1.0).min_h(0.0).scroll(ScrollSpec {
                    stick_bottom: false,
                })),
        )
        .build(k, layer);
}
