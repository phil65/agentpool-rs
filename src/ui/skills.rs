//! Skills Inspector slide-over sheet: browse ACP-advertised skills and locally discovered
//! `.agents/skills` / `.claude/skills` (`SKILL.md`), attach skills to the prompt composer,
//! or inspect `SKILL.md` in the syntax-highlighted read-only `Editor` sheet.

use std::path::PathBuf;

use gpui_kit::{
    AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, Styled as _, TestSupportExt as _, Window,
    component::{
        ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _,
        button::*,
        h_flex,
        input::{Input, InputEvent, InputState},
        label::Label,
        scroll::ScrollableElement as _,
        tag::Tag,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};

use agentpool_core::thread::{InspectableSkillSource, merge_skills_for_inspector};

use crate::chat::ChatAI;

struct SkillsInspectorView {
    chat: Entity<ChatAI>,
    search_input: Entity<InputState>,
}

impl SkillsInspectorView {
    fn new(chat: Entity<ChatAI>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Filter skills by name, description, or path...")
        });
        cx.subscribe_in(
            &search_input,
            window,
            |_this, _entity, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        )
        .detach();
        Self { chat, search_input }
    }
}

impl Render for SkillsInspectorView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self
            .search_input
            .read(cx)
            .value()
            .trim()
            .to_ascii_lowercase();
        let (cwd_display, is_connected, skills) = {
            let chat = self.chat.read(cx);
            let conn = chat.active_connection();
            let cwd = conn.active_session_cwd(cx);
            let agent_commands = conn.active_session().thread.read(cx).available_commands();
            let merged = merge_skills_for_inspector(agent_commands, &conn.local_skills);
            (cwd.display().to_string(), conn.is_connected(), merged)
        };

        let total_count = skills.len();
        let filtered: Vec<_> = skills
            .into_iter()
            .filter(|s| {
                query.is_empty()
                    || s.name.to_ascii_lowercase().contains(&query)
                    || s.description
                        .as_deref()
                        .is_some_and(|d| d.to_ascii_lowercase().contains(&query))
                    || s.path.as_ref().is_some_and(|p| {
                        p.display()
                            .to_string()
                            .to_ascii_lowercase()
                            .contains(&query)
                    })
            })
            .collect();

        let mut list = div()
            .flex()
            .flex_col()
            .gap_1p5()
            .flex_grow(1.0)
            .min_h_0()
            .overflow_y_scrollbar();

        if filtered.is_empty() {
            let empty_msg = if total_count == 0 {
                "No agent-advertised or local skills found (.agents/skills/*/SKILL.md or .claude/skills/*/SKILL.md)."
            } else {
                "No skills match your filter."
            };
            list = list.child(
                Label::new(empty_msg)
                    .id("skills-inspector-empty")
                    .text_xs()
                    .text_color(cx.theme().muted_foreground),
            );
        } else {
            for (ix, skill) in filtered.into_iter().enumerate() {
                let name_for_inspect = skill.name.clone();
                let path_for_inspect: Option<PathBuf> = skill.path.clone();
                let name_for_attach = skill.name.clone();
                let can_attach = is_connected && skill.advertised_by_agent;

                let source_tag = match skill.source {
                    InspectableSkillSource::Agent => Tag::info().outline().xsmall().child("Agent"),
                    InspectableSkillSource::LocalProject => {
                        Tag::success().outline().xsmall().child("Project")
                    }
                    InspectableSkillSource::LocalUser => {
                        Tag::secondary().outline().xsmall().child("User")
                    }
                };

                list = list.child(
                    div()
                        .id(("skill-inspector-row", ix))
                        .test_support()
                        .p_2()
                        .rounded_md()
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().secondary)
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex_grow(1.0)
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .flex_wrap()
                                        .gap_1p5()
                                        .child(
                                            Icon::new(IconName::BookOpen)
                                                .xsmall()
                                                .text_color(cx.theme().info),
                                        )
                                        .child(
                                            Label::new(skill.name.clone())
                                                .id(("skill-inspector-name", ix))
                                                .text_sm(),
                                        )
                                        .child(source_tag),
                                )
                                .when_some(skill.description.clone(), |d, desc| {
                                    d.child(
                                        Label::new(desc)
                                            .id(("skill-inspector-desc", ix))
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground),
                                    )
                                })
                                .when_some(skill.path.clone(), |d, path| {
                                    d.child(
                                        Label::new(path.display().to_string())
                                            .id(("skill-inspector-path", ix))
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground),
                                    )
                                }),
                        )
                        .child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .flex_shrink_0()
                                .when(can_attach, |d| {
                                    d.child(
                                        Button::new(SharedString::from(format!(
                                            "skill-attach-btn-{ix}"
                                        )))
                                        .outline()
                                        .xsmall()
                                        .cursor_pointer()
                                        .label("Attach")
                                        .on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                this.chat.update(cx, |chat, cx| {
                                                    chat.attach_skill(name_for_attach.clone(), cx);
                                                });
                                                window.close_sheet(cx);
                                            }),
                                        ),
                                    )
                                })
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "skill-inspect-btn-{ix}"
                                    )))
                                    .primary()
                                    .xsmall()
                                    .cursor_pointer()
                                    .disabled(path_for_inspect.is_none())
                                    .label("Inspect")
                                    .tooltip(if path_for_inspect.is_some() {
                                        "Open SKILL.md in read-only syntax-highlighted viewer"
                                    } else {
                                        "No local SKILL.md path reported by agent"
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if let Some(path) = path_for_inspect.clone() {
                                            let skill_name = name_for_inspect.clone();
                                            this.chat.update(cx, |chat, cx| {
                                                chat.inspect_skill_file(
                                                    &skill_name,
                                                    path,
                                                    window,
                                                    cx,
                                                );
                                            });
                                        }
                                    })),
                                ),
                        ),
                );
            }
        }

        div()
            .id("skills-inspector-sheet")
            .test_support()
            .flex()
            .flex_col()
            .gap_3()
            .size_full()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        Label::new(format!("Workspace: {cwd_display}"))
                            .id("skills-inspector-cwd")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        Button::new("skills-inspector-rescan")
                            .outline()
                            .xsmall()
                            .cursor_pointer()
                            .label("Rescan")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.chat.update(cx, |chat, cx| {
                                    chat.force_rescan_workspace_and_skills(cx);
                                });
                            })),
                    ),
            )
            .child(Input::new(&self.search_input))
            .child(list)
    }
}

/// Open the Skills Inspector slide-over sheet.
pub(crate) fn open_skills_inspector_sheet(
    chat: Entity<ChatAI>,
    window: &mut Window,
    cx: &mut Context<ChatAI>,
) {
    let view = cx.new(|cx| SkillsInspectorView::new(chat, window, cx));
    window.open_sheet(cx, move |sheet, _window, _cx| {
        sheet
            .title("Skills Inspector")
            .size(px(580.))
            .child(view.clone())
    });
}
