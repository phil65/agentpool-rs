//! Chrome around the transcript: the quick-connect bar, the subagent breadcrumb header and
//! read-only footer, and the in-transcript search bar. The transcript itself is
//! [`super::timeline`].

use agentpool_core::thread::total_match_count;
use rune::{El, Tx, col, el, row, spacer, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, FindBar, FindBarAppearance, Kit,
    Spinner, TextInput,
};
use rune_theme_opencode::icons;

use crate::state::{AppState, PaneTarget};

pub fn render_connect_bar(s: &AppState, target: &PaneTarget, k: &Kit) -> El {
    let conn = target.connection(s);
    let profiles = s.agent_profiles.profiles();
    let mut card = col()
        .key(target.key("connect-bar"))
        .w_full()
        .padding(12.0)
        .gap(10.0)
        .radius(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted);

    if !profiles.is_empty() {
        let mut prof_row = row()
            .key(target.key("profile-pills"))
            .w_full()
            .center_y()
            .gap(6.0)
            .flex_wrap();
        prof_row = prof_row.child(
            text("Saved agents:")
                .font(k.ty.small_medium)
                .color(k.c.text_muted),
        );
        for (ix, p) in profiles.iter().enumerate() {
            let pid = p.id.clone();
            let pane_id = target.pane_id;
            let is_sel = s.selected_profile_id.as_deref() == Some(p.id.as_str());
            prof_row = prof_row.child(
                el().key(target.key(&format!("quick-prof-{ix}"))).child(
                    Button::new(p.name.clone())
                        .variant(if is_sel {
                            ButtonVariant::Contrast
                        } else {
                            ButtonVariant::Outline
                        })
                        .control_size(ControlSize::Regular)
                        .on_press(move |app: &mut AppState| {
                            app.focus_pane(pane_id);
                            app.connect_profile_by_id(&pid);
                        })
                        .build(k),
                ),
            );
        }
        card = card.child(prof_row);
    }

    let pane_id_submit = target.pane_id;
    let pane_id_press = target.pane_id;
    let quick_row = row()
        .key(target.key("quick-connect-row"))
        .w_full()
        .center_y()
        .gap(8.0)
        .child(
            el().key(target.key("connect-input-wrap"))
                .grow(1.0)
                .min_w(0.0)
                .child(
                    TextInput::new(&s.connect_command)
                        .width(None)
                        .placeholder("ACP command (e.g. claude-agent-acp) or ws:// / https:// URL…")
                        .on_edit(|app: &mut AppState| &mut app.connect_command)
                        .on_submit(move |app: &mut AppState, _| {
                            app.focus_pane(pane_id_submit);
                            let cmd = app.connect_command.text.clone();
                            app.connect_quick_command(&cmd);
                        })
                        .build(k),
                ),
        )
        .child(
            Button::new(if conn.is_connecting() {
                "Connecting…"
            } else {
                "Connect"
            })
            .variant(ButtonVariant::Contrast)
            .control_size(ControlSize::Regular)
            .on_press(move |app: &mut AppState| {
                app.focus_pane(pane_id_press);
                let cmd = app.connect_command.text.clone();
                app.connect_quick_command(&cmd);
            })
            .build(k),
        )
        .child(
            Button::new("Manage")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .icon(&icons::SETTINGS_GEAR)
                .on_press(|app: &mut AppState| app.open_agents_modal())
                .build(k),
        );

    card.child(quick_row)
}

pub fn render_subagent_chrome(
    s: &AppState,
    target: &PaneTarget,
    sub_sid: &str,
    k: &Kit,
) -> (El, El) {
    let session = target.session(s);
    let root = &session.thread;
    let crumbs = root.breadcrumb_path(sub_sid).unwrap_or_else(|| {
        vec![
            (String::new(), "Main session".to_string()),
            (sub_sid.to_string(), sub_sid.to_string()),
        ]
    });
    let parent_sub_id = root.find_parent_subagent_id(sub_sid);
    let viewed = session.thread_for(Some(sub_sid));
    let is_running = viewed.is_running();
    let can_cancel = viewed.can_cancel();
    let description = viewed.description().map(str::to_string);

    let back_target = parent_sub_id.clone();
    let t_back = target.clone();
    let mut crumb_row = row()
        .key(target.key("sub-crumbs"))
        .center_y()
        .gap(6.0)
        .flex_wrap()
        .child(
            Button::new("Back")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .icon(&icons::ARROW_LEFT)
                .on_press(move |app: &mut AppState| {
                    app.inspect_subagent_for(&t_back, back_target.clone())
                })
                .build(k)
                .key(target.key("sub-back")),
        );

    if is_running {
        crumb_row = crumb_row.child(
            Spinner::new()
                .size(14.0)
                .build(k)
                .key(target.key("sub-spinner")),
        );
    }

    let last = crumbs.len().saturating_sub(1);
    for (ix, (cid, label)) in crumbs.into_iter().enumerate() {
        if ix > 0 {
            crumb_row = crumb_row.child(text("/").font(k.ty.small).color(k.c.text_faint));
        }
        if ix == last {
            crumb_row = crumb_row.child(text(label).font(k.ty.small_medium).color(k.c.text_base));
        } else {
            let sub_target = if ix == 0 { None } else { Some(cid) };
            let t_crumb = target.clone();
            crumb_row = crumb_row.child(
                el().key(target.key(&format!("crumb-{ix}"))).child(
                    Button::new(label)
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Regular)
                        .on_press(move |app: &mut AppState| {
                            app.inspect_subagent_for(&t_crumb, sub_target.clone())
                        })
                        .build(k),
                ),
            );
        }
    }

    let mut top = row()
        .key(target.key("sub-top-row"))
        .w_full()
        .center_y()
        .gap(8.0)
        .child(crumb_row)
        .child(spacer())
        .child(
            Badge::new(if is_running { "Running" } else { "Idle" })
                .variant(if is_running {
                    BadgeVariant::Accent
                } else {
                    BadgeVariant::Subtle
                })
                .build(k),
        );

    if can_cancel && is_running {
        let cancel_id = sub_sid.to_string();
        let t_cancel = target.clone();
        top = top.child(
            Button::new("Cancel subagent")
                .variant(ButtonVariant::Danger)
                .control_size(ControlSize::Regular)
                .on_press(move |app: &mut AppState| {
                    app.cancel_subagent_for(&t_cancel, cancel_id.clone())
                })
                .build(k),
        );
    }

    let mut header = col()
        .key(target.key("subagent-header"))
        .w_full()
        .padding(10.0)
        .gap(4.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .child(top);
    if let Some(desc) = description.filter(|d| !d.trim().is_empty()) {
        header = header.child(text(desc).font(k.ty.small).color(k.c.text_muted));
    }

    let footer_back = parent_sub_id;
    let t_ftr = target.clone();
    let footer = row()
        .key(target.key("subagent-footer"))
        .w_full()
        .padding(10.0)
        .center_y()
        .gap(8.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .child(
            text(
                "Inspecting subagent transcript (read-only) — prompts send to the parent session.",
            )
            .font(k.ty.small)
            .color(k.c.text_muted),
        )
        .child(spacer())
        .child(
            Button::new("Return to parent")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .on_press(move |app: &mut AppState| {
                    app.inspect_subagent_for(&t_ftr, footer_back.clone())
                })
                .build(k),
        );

    (header, footer)
}

pub fn render_search_bar(s: &AppState, target: &PaneTarget, k: &Kit) -> Option<El> {
    let session = target.session(s);
    if !session.search_open {
        return None;
    }
    let query = session.search_input.text.trim();
    let total_entries = session.search_matches.len();
    let total_hits = total_match_count(&session.search_matches);
    let active = (total_entries > 0).then(|| session.search_cursor.min(total_entries - 1));

    let t_edit = target.clone();
    let t_change = target.clone();
    let t_step = target.clone();
    let t_close = target.clone();
    let mut bar = FindBar::new(&session.search_input)
        .key(target.key("transcript-search-bar"))
        .appearance(FindBarAppearance::Inline)
        .boxed_input(true)
        .autofocus()
        .placeholder("Search transcript…")
        .previous_shortcut("shift+enter")
        .next_shortcut("enter")
        .close_shortcut("escape")
        .matches(active, total_entries)
        .on_edit(move |app: &mut AppState| &mut t_edit.session_mut(app).search_input)
        .on_change(move |app: &mut AppState, tx: &mut Tx| {
            let sub = t_change.effective_subagent_id(app).map(str::to_string);
            t_change
                .session_mut(app)
                .recompute_search_for(sub.as_deref());
            reveal_search_hit_for(app, &t_change, tx);
        })
        .on_step(move |app: &mut AppState, forward: bool, tx: &mut Tx| {
            let sub = t_step.effective_subagent_id(app).map(str::to_string);
            let session = t_step.session_mut(app);
            let q = session.search_input.text.trim().to_string();
            if session.search_query_applied.as_deref() != Some(q.as_str()) {
                session.recompute_search_for(sub.as_deref());
            } else {
                session.step_search(if forward { 1 } else { -1 });
            }
            reveal_search_hit_for(app, &t_step, tx);
        })
        .on_close(move |app: &mut AppState, _| {
            t_close.session_mut(app).search_open = false;
        });

    if !query.is_empty() && total_hits > total_entries {
        bar = bar.status_text(format!(
            "{} / {} entries ({total_hits} hits)",
            session.search_cursor + 1,
            total_entries
        ));
    }

    Some(
        bar.build(k)
            .radius(k.radius.md)
            .border(1.0, k.c.border_muted),
    )
}

/// Scroll the transcript so turn `turn` (of [`OpenSessionState::turn_outline`]) starts near the
/// top of the viewport. The last turn of a session that is still at its bottom keeps following.
///
/// [`OpenSessionState::turn_outline`]: crate::state::OpenSessionState::turn_outline
#[cfg(test)]
pub fn jump_to_turn(app: &mut AppState, turn: usize, tx: &mut Tx) {
    let target = app.focused_pane_target();
    jump_to_turn_for(app, &target, turn, tx);
}

pub fn jump_to_turn_for(app: &mut AppState, target: &PaneTarget, turn: usize, tx: &mut Tx) {
    let sub = target.effective_subagent_id(app).map(str::to_string);
    let session = target.session(app);
    let turns = session.turn_outline_for(sub.as_deref());
    let Some(turn_info) = turns.get(turn) else {
        return;
    };
    let scroll_key = target.scroll_key(app);
    if turn + 1 == turns.len() && turn_info.running {
        target.session_mut(app).transcript_far_from_bottom = false;
        tx.scroll_to_bottom(scroll_key);
        return;
    }
    let Some(raw_row_key) = super::timeline::row_key_for_entry(
        session.thread_for(sub.as_deref()).entries(),
        turn_info.entries.start,
    ) else {
        return;
    };
    tx.release_stick_bottom(scroll_key);
    tx.scroll_key_to(target.key(&raw_row_key), 12.0);
}

fn reveal_search_hit_for(app: &AppState, target: &PaneTarget, tx: &mut Tx) {
    let session = target.session(app);
    let Some(ix) = session.current_search_entry() else {
        return;
    };
    let sub = target.effective_subagent_id(app);
    let Some(raw_row_key) =
        super::timeline::row_key_for_entry(session.thread_for(sub).entries(), ix)
    else {
        return;
    };
    let scroll_key = target.scroll_key(app);
    tx.release_stick_bottom(scroll_key.clone());
    tx.scroll_center_unless_visible_in(scroll_key, target.key(&raw_row_key));
}

#[cfg(test)]
mod tests {
    use agentpool_core::services::agent::{AgentEvent, FieldPatch, ToolCallBlock};
    use rune::{Env, Runtime};
    use rune_kit::diff::{DiffState, parse};

    use crate::ui::timeline::{TERMINAL_TAIL_LINES, diff_view_height, tail_lines};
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

    fn patch_with_lines(n: usize) -> String {
        let mut p = format!("--- a/f.txt\n+++ b/f.txt\n@@ -1,{n} +1,{n} @@\n");
        for i in 0..n {
            p.push_str(&format!("-old {i}\n+new {i}\n"));
        }
        p
    }

    #[test]
    fn diff_height_fits_small_patches_and_caps_large_ones() {
        let small = DiffState::new(parse(&patch_with_lines(1)));
        let h_small = diff_view_height(&small);
        // header + 2 lines, far below the old fixed 180pt box
        assert!(h_small < 120.0, "small diff height {h_small}");
        let large = DiffState::new(parse(&patch_with_lines(500)));
        assert_eq!(diff_view_height(&large), 420.0);
    }

    #[test]
    fn terminal_output_keeps_only_the_tail() {
        let text: String = (0..1000).map(|i| format!("line {i}\n")).collect();
        let out = tail_lines(text.trim_end(), TERMINAL_TAIL_LINES);
        assert!(out.starts_with("… 600 earlier lines not shown\n"));
        assert!(out.ends_with("line 999"));
        assert_eq!(out.lines().count(), TERMINAL_TAIL_LINES + 1);
        assert_eq!(tail_lines("a\nb", 5), "a\nb");
    }

    #[test]
    fn full_scene_diff_box_sizes_to_content() {
        let rt = make_runtime(demo::scene_full);
        let session = rt.state.active_session();
        let (_, state) = session
            .diff_states
            .get("tc-diff:0")
            .expect("diff state synced");
        let expected = diff_view_height(state);
        let entries = session.thread.entries();
        let ix = entries
            .iter()
            .position(|e| matches!(e, agentpool_core::thread::ThreadEntry::ToolCall(tc) if tc.id == "tc-diff"))
            .expect("diff tool call");
        let (rect, _) = rt
            .presented(&format!("tc-diff-box-{ix}-0"))
            .expect("diff box presented");
        assert!(
            (rect[3] - expected).abs() < 1.0,
            "box {rect:?} vs {expected}"
        );
        assert!(expected < 180.0);
    }

    /// claude-agent-acp runs subagents as sessions of their own: no tool call in the parent,
    /// only `subagent_update` and the task as a session message. That message is the launch row.
    #[test]
    fn navigators_know_the_turns_on_screen_and_can_jump_to_any_turn() {
        let mut rt = make_runtime(demo::scene_full);
        rt.update(|s, _| demo::seed_long_session(s, 60));
        settle(&mut rt);
        let session = rt.state.active_session();
        let turns = session.turn_outline();
        assert!(turns.len() > 60, "{} turns", turns.len());
        let on_screen = session.visible_turns();
        assert_eq!(
            on_screen.end,
            turns.len(),
            "opens at the bottom: {on_screen:?}"
        );

        rt.update(|s, tx| super::jump_to_turn(s, 10, tx));
        settle(&mut rt);
        let on_screen = rt.state.active_session().visible_turns();
        assert!(
            on_screen.contains(&10),
            "turn 10 on screen after the jump: {on_screen:?}"
        );
        assert!(rt.state.active_session().transcript_far_from_bottom);
    }

    /// The outline cache updates its turns in place (`Rc::make_mut`) only while no view keeps
    /// the previous outline: a streamed token then copies no turns.
    #[test]
    fn views_do_not_keep_the_turn_outline_between_frames() {
        let mut rt = make_runtime(demo::scene_full);
        rt.update(|s, _| demo::seed_varied_session(s, 40));
        settle(&mut rt);
        let outline = rt.state.active_session().turn_outline();
        assert_eq!(
            std::rc::Rc::strong_count(&outline),
            2,
            "the cache and this test only"
        );
    }

    #[test]
    fn subagents_without_a_tool_call_get_a_launch_row_that_opens_them() {
        use agentpool_core::services::agent::SessionActivity;

        let mut rt = make_runtime(demo::scene_full);
        let sid = rt
            .state
            .active_session()
            .thread
            .session_id()
            .unwrap()
            .to_string();
        let wrap = |event: AgentEvent| AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(event),
        };
        rt.update(|s, _| {
            s.handle_agent_events_for(
                1,
                vec![
                    wrap(AgentEvent::SubagentUpdated {
                        parent_session_id: sid.clone(),
                        session_id: "agent_n".into(),
                        title: FieldPatch::Set("Fix the build".into()),
                        description: FieldPatch::Unchanged,
                        state: FieldPatch::Set(SessionActivity::Running),
                        cwd: FieldPatch::Unchanged,
                        cancellable: FieldPatch::Set(true),
                    }),
                    wrap(AgentEvent::SessionMessagePatch {
                        message_id: "toolu_native".into(),
                        sender_session_id: FieldPatch::Set(sid.clone()),
                        recipient_session_id: FieldPatch::Set("agent_n".into()),
                        content: FieldPatch::Set("Make the build pass".into()),
                    }),
                ],
            );
        });
        settle(&mut rt);
        let ix = rt.state.active_session().thread.entries().len() - 1;
        let head = format!("entry-sm-{ix}-head");
        assert!(rt.presented(&head).is_some(), "launch row {head} is shown");
        rt.click(&head);
        assert_eq!(
            rt.state.active_session().viewed_subagent_id.as_deref(),
            Some("agent_n")
        );
    }

    #[test]
    fn subagent_tool_call_diffs_get_diff_states() {
        let mut rt = make_runtime(demo::scene_subagent);
        let sid = rt
            .state
            .active_session()
            .thread
            .session_id()
            .expect("demo session id")
            .to_string();
        rt.update(|s, _| {
            s.handle_agent_events_for(
                1,
                vec![AgentEvent::SessionEvent {
                    session_id: sid.clone(),
                    event: Box::new(AgentEvent::SubagentEvent {
                        session_id: "sub-audit".into(),
                        event: Box::new(AgentEvent::ToolCallUpdate {
                            id: "tc-sub-edit".into(),
                            title: FieldPatch::Set("Edit f.txt".into()),
                            name: None,
                            kind: FieldPatch::Set("edit".into()),
                            status: FieldPatch::Set("in_progress".into()),
                            blocks: FieldPatch::Set(vec![ToolCallBlock::Diff {
                                patch: Some(patch_with_lines(2)),
                                changed_files: 1,
                            }]),
                            locations: FieldPatch::Unchanged,
                            raw_input: FieldPatch::Unchanged,
                            raw_output: FieldPatch::Unchanged,
                            cancellable: FieldPatch::Unchanged,
                        }),
                    }),
                }],
            );
        });
        // The edit folds into an activity group with the subagent's earlier read: unfold both.
        rt.update(|s, _| {
            let scope = s.active_session().view_scope().to_string();
            let views = &mut s.active_session_mut().entry_view_state;
            views.toggle_tool_call(&scope, "activity-tc-sub-read", false);
            views.toggle_tool_call(&scope, "tc-sub-edit", false);
        });
        settle(&mut rt);
        assert!(
            rt.state
                .active_session()
                .diff_states
                .contains_key("tc-sub-edit:0")
        );
        let ix = rt.state.active_session().viewed_thread().entries().len() - 1;
        assert!(rt.presented(&format!("tc-diff-box-{ix}-0")).is_some());
    }

    #[test]
    fn same_length_patch_edit_refreshes_diff_state() {
        let mut s = AppState::init();
        demo::scene_full(&mut s);
        let sid = s.active_session().thread.session_id().unwrap().to_string();
        let edit = |patch: &str| AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::ToolCallUpdate {
                id: "tc-diff".into(),
                title: FieldPatch::Unchanged,
                name: None,
                kind: FieldPatch::Unchanged,
                status: FieldPatch::Unchanged,
                blocks: FieldPatch::Set(vec![ToolCallBlock::Diff {
                    patch: Some(patch.to_string()),
                    changed_files: 1,
                }]),
                locations: FieldPatch::Unchanged,
                raw_input: FieldPatch::Unchanged,
                raw_output: FieldPatch::Unchanged,
                cancellable: FieldPatch::Unchanged,
            }),
        };
        let a = "--- a/f\n+++ b/f\n@@ -1 +1 @@\n-aaa\n+bbb\n";
        let b = "--- a/f\n+++ b/f\n@@ -1 +1 @@\n-aaa\n+ccc\n";
        s.handle_agent_events_for(1, vec![edit(a)]);
        s.handle_agent_events_for(1, vec![edit(b)]);
        let (_, st) = s.active_session().diff_states.get("tc-diff:0").unwrap();
        let text: Vec<&str> = st.files()[0].hunks[0]
            .lines
            .iter()
            .map(|l| l.text.as_str())
            .collect();
        assert_eq!(text, ["aaa", "ccc"]);
    }

    #[test]
    fn search_steps_through_hits_and_wraps() {
        let mut s = AppState::init();
        demo::scene_full(&mut s);
        let session = s.active_session_mut();
        session.search_input = rune::TextEdit::new("agentpool");
        session.recompute_search();
        let n = session.search_matches.len();
        assert!(n >= 2, "expected several hits, got {n}");
        assert_eq!(session.search_cursor, 0);
        session.step_search(1);
        assert_eq!(session.search_cursor, 1);
        session.step_search(-2);
        assert_eq!(session.search_cursor, n - 1);
        // recomputing the same query keeps the cursor; a new query resets it
        session.recompute_search();
        assert_eq!(session.search_cursor, n - 1);
        session.search_input = rune::TextEdit::new("cargo");
        session.recompute_search();
        assert_eq!(session.search_cursor, 0);
    }

    #[test]
    fn an_open_search_finds_new_messages() {
        let mut s = AppState::init();
        demo::scene_full(&mut s);
        let sid = s.active_session().thread.session_id().unwrap().to_string();
        let say = |s: &mut AppState, text: &str| {
            let event = agentpool_core::services::agent::AgentEvent::AgentMessageChunk {
                message_id: "m-new".into(),
                text: text.into(),
            };
            let event = agentpool_core::services::agent::AgentEvent::SessionEvent {
                session_id: sid.clone(),
                event: Box::new(event),
            };
            s.handle_agent_events_for(1, vec![event]);
            let session = s.active_session();
            (session.search_matches.len(), session.search_cursor)
        };
        let session = s.active_session_mut();
        session.search_open = true;
        session.search_input = rune::TextEdit::new("agentpool");
        session.recompute_search();
        let n = session.search_matches.len();
        session.step_search(1);
        assert_eq!(say(&mut s, "Now to agent"), (n, 1));
        assert_eq!(say(&mut s, "pool-rs"), (n + 1, 1));
        let found = s.active_session().search_matches.clone();
        s.active_session_mut().recompute_search();
        assert_eq!(s.active_session().search_matches, found);

        // Not while the search is closed.
        s.active_session_mut().search_open = false;
        s.active_session_mut().search_matches.clear();
        assert_eq!(say(&mut s, "."), (0, 1));
    }

    #[test]
    fn scrolling_up_shows_jump_to_latest_and_pressing_it_returns_to_bottom() {
        let mut rt = make_runtime(demo::scene_full);
        // Make the transcript much taller than the viewport.
        let sid = rt
            .state
            .active_session()
            .thread
            .session_id()
            .unwrap()
            .to_string();
        let filler: Vec<AgentEvent> = (0..30)
            .map(|i| AgentEvent::SessionEvent {
                session_id: sid.clone(),
                event: Box::new(AgentEvent::AgentMessageChunk {
                    message_id: "msg-filler".into(),
                    text: format!("Filler paragraph {i}.\n\n"),
                }),
            })
            .collect();
        rt.update(|s, _| s.handle_agent_events_for(1, filler));
        settle(&mut rt);
        assert!(rt.presented("jump-to-latest").is_none());

        let key = rt.state.active_session().transcript_scroll_key();
        let k2 = key.clone();
        rt.update(move |_, tx| tx.scroll_to_y(k2, 0.0));
        settle(&mut rt);
        assert!(rt.state.active_session().transcript_far_from_bottom);
        assert!(rt.presented("jump-to-latest").is_some());

        // Pointer events at the button: `Runtime::click` runs `settle_all`, which lets the
        // stick-bottom viewport return to its end before clicking.
        let (jx, jy) = rt.find("jump-to-latest").expect("jump-to-latest");
        rt.pointer_move(jx, jy);
        rt.pointer_down(jx, jy);
        rt.pointer_up(jx, jy);
        settle(&mut rt);
        assert!(!rt.state.active_session().transcript_far_from_bottom);
        assert!(rt.presented("jump-to-latest").is_none());
        let (_, y) = rt.scroll_offset_f64(&key).expect("scroll offset");
        assert!(y > 100.0, "should be back near the bottom, y={y}");
    }

    #[test]
    fn transcript_viewport_key_is_scoped_per_session_and_subagent() {
        let mut s = AppState::init();
        demo::scene_full(&mut s);
        let root_key = s.active_session().transcript_scroll_key();
        s.inspect_subagent(Some("sub-audit".into()));
        let sub_key = s.active_session().transcript_scroll_key();
        assert_ne!(root_key, sub_key);
        assert!(root_key.contains(s.active_session().thread.session_id().unwrap()));
    }

    #[test]
    fn tool_runs_fold_into_an_activity_row_that_unfolds_on_click() {
        let mut rt = make_runtime(demo::scene_full);
        settle(&mut rt);
        assert!(rt.presented("activity-tc-read-1-head").is_some());
        assert!(
            rt.presented("entry-tc-tc-read-2").is_none(),
            "folded by default"
        );
        let key = rt.state.active_session().transcript_scroll_key();
        rt.update(move |_, tx| {
            tx.release_stick_bottom(key.clone());
            tx.scroll_center_unless_visible_in(key, "activity-tc-read-1");
        });
        settle(&mut rt);
        // Press where the header is drawn: `Runtime::click` runs `settle_all`, which lets the
        // stick-bottom viewport glide back to its end in the headless harness.
        let ([x, y, w, h], _) = rt
            .presented("activity-tc-read-1-head")
            .expect("header drawn");
        let (px, py) = (x + w.min(40.0) / 2.0, y + h / 2.0);
        rt.pointer_move(px, py);
        rt.pointer_down(px, py);
        rt.pointer_up(px, py);
        settle(&mut rt);
        assert!(rt.presented("entry-tc-tc-read-2").is_some());
        assert!(rt.presented("entry-tc-tc-scan-cmd").is_some());
    }

    #[test]
    fn hovering_a_shell_command_opens_its_parsed_flow() {
        let mut rt = make_runtime(demo::scene_shell_hover);
        settle(&mut rt);
        assert!(rt.presented("entry-tc-tc-scan-shell-body").is_some());
        rt.update(|s, _| s.active_session_mut().shell_hover = None);
        settle(&mut rt);
        assert!(rt.presented("entry-tc-tc-scan-shell-body").is_none());
    }

    #[test]
    fn long_shell_commands_truncate_inside_the_column() {
        let mut rt = make_runtime(demo::scene_long_command);
        settle(&mut rt);
        let ([cx, _, cw, _], _) = rt.presented("transcript-entries").expect("column drawn");
        let ([x, _, w, _], _) = rt.presented("entry-tc-tc-long-cmd").expect("command drawn");
        assert!(
            x + w <= cx + cw + 0.5,
            "command row [{x}, {w}] overflows the column [{cx}, {cw}]"
        );
    }

    #[test]
    fn permission_prompts_explain_shell_commands() {
        let mut rt = make_runtime(demo::scene_overlays);
        settle(&mut rt);
        assert!(rt.presented("perm-shell-tree").is_some());
        assert!(rt.presented("perm-shell-deletes").is_some());
        assert!(rt.presented("perm-shell-writes").is_some());
    }

    /// Manual benchmark: `cargo test --release -p agentpool-rs bench_streaming -- --ignored --nocapture`.
    /// Streams 60 tokens into the live message of sessions of different lengths and prints the
    /// mean time per token (state update + one frame).
    #[test]
    #[ignore]
    fn bench_streaming_token_cost_by_session_length() {
        use std::time::Instant;
        for turns in [0usize, 100, 1000] {
            let mut rt = make_runtime(demo::scene_full);
            rt.update(|s, _| demo::seed_long_session(s, turns));
            settle(&mut rt);
            let sid = rt
                .state
                .active_session()
                .thread
                .session_id()
                .unwrap()
                .to_string();
            rt.update(|s, _| {
                s.handle_agent_events_for(
                    1,
                    vec![AgentEvent::SessionEvent {
                        session_id: sid.clone(),
                        event: Box::new(AgentEvent::SessionState(
                            agentpool_core::services::agent::SessionActivity::Running,
                        )),
                    }],
                )
            });
            settle(&mut rt);
            let entries = rt.state.active_session().thread.entries().len();
            let start = Instant::now();
            let n = 60;
            for i in 0..n {
                let sid = sid.clone();
                rt.update(move |s, _| {
                    s.handle_agent_events_for(
                        1,
                        vec![AgentEvent::SessionEvent {
                            session_id: sid,
                            event: Box::new(AgentEvent::AgentMessageChunk {
                                message_id: "m-live".into(),
                                text: format!("token {i} "),
                            }),
                        }],
                    )
                });
                rt.frame(1.0 / 60.0);
            }
            let per = start.elapsed() / n;
            let entries_now = rt.state.active_session().thread.entries();
            let last = crate::ui::timeline::row_key_for_entry(entries_now, entries_now.len() - 1)
                .expect("row of the streamed message");
            assert!(
                rt.presented(&last).is_some(),
                "streamed message {last} is mounted"
            );
            eprintln!("turns {turns:>5} entries {entries:>5}: {per:?} per streamed token");
        }
    }

    /// Manual benchmark: `cargo test --release -p agentpool-rs bench_composer -- --ignored --nocapture`.
    /// Types 60 characters into the composer and jumps across unmeasured turns on sessions of
    /// different lengths.
    #[test]
    #[ignore]
    fn bench_composer_typing_and_scroll_by_session_length() {
        use std::time::Instant;
        for turns in [0usize, 100, 1000] {
            let mut rt = make_runtime(demo::scene_full);
            rt.update(|s, _| demo::seed_long_session(s, turns));
            settle(&mut rt);
            let entries = rt.state.active_session().thread.entries().len();

            let n = 60u32;
            let start_type = Instant::now();
            for i in 0..n {
                let ch = char::from_u32(b'a' as u32 + (i % 26)).unwrap();
                rt.update(move |s, _| {
                    let mut next = s.active_session().composer.text.clone();
                    next.push(ch);
                    s.active_session_mut().composer = rune::TextEdit::new(&next);
                });
                rt.frame(1.0 / 60.0);
            }
            let per_key = start_type.elapsed() / n;

            let total_turns = rt.state.active_session().turn_outline().len();
            let jumps = 10u32;
            let start_jump = Instant::now();
            for j in 0..jumps {
                let target = (j as usize * total_turns) / (jumps as usize).max(1);
                rt.update(move |s, tx| super::jump_to_turn(s, target, tx));
                rt.frame(1.0 / 60.0);
            }
            let per_jump = start_jump.elapsed() / jumps;
            eprintln!(
                "turns {turns:>5} entries {entries:>5}: {per_key:?} per keystroke, {per_jump:?} per cold turn jump"
            );
        }
    }

    #[test]
    fn anchored_cursor_buttons_dispatch_fork_and_rewind() {
        use agentpool_core::services::agent::{
            AgentRequest, CursorAnchorUi, CursorCapabilitiesUi, CursorPositionUi,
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
        // Inject an ACP user message with a canonical message_id and anchor a fork+rewind cursor to it.
        rt.update(move |s, _| {
            s.connection_mut(1).unwrap().request_tx = req_tx;
            s.handle_agent_events_for(
                1,
                vec![
                    AgentEvent::SessionEvent {
                        session_id: sid.clone(),
                        event: Box::new(AgentEvent::UserMessageChunk {
                            message_id: "u-cursor-test".into(),
                            text: "Checkpoint turn".into(),
                        }),
                    },
                    AgentEvent::SessionEvent {
                        session_id: sid.clone(),
                        event: Box::new(AgentEvent::CursorUpdated {
                            session_id: sid,
                            cursor: Some("cur-u1".into()),
                            anchor: Some(CursorAnchorUi::UserMessage {
                                message_id: "u-cursor-test".into(),
                                position: CursorPositionUi::Before,
                            }),
                            capabilities: FieldPatch::Set(CursorCapabilitiesUi {
                                can_fork: true,
                                can_rewind: true,
                            }),
                        }),
                    },
                ],
            );
        });
        let scroll_key = rt.state.active_session().transcript_scroll_key();
        rt.update(move |_, tx| tx.scroll_to_y(scroll_key, 0.0));
        settle(&mut rt);

        let target_entry_ix = rt
            .state
            .active_session()
            .thread
            .entries()
            .iter()
            .position(|e| {
                matches!(
                    e,
                    agentpool_core::thread::ThreadEntry::User(u)
                        if u.message_id.as_deref() == Some("u-cursor-test")
                )
            })
            .expect("user message bound to u-cursor-test");
        let raw_key = agentpool_core::thread::entry_key(
            &rt.state.active_session().thread.entries()[target_entry_ix],
            target_entry_ix,
        );
        let row_key = raw_key;

        let fork_key = format!("{row_key}-cursor-fork");
        let rewind_key = format!("{row_key}-cursor-rewind");
        let ([fx, fy, fw, fh], _) = rt
            .presented(&fork_key)
            .expect("per-entry fork button rendered");
        rt.pointer_move(fx + fw / 2.0, fy + fh / 2.0);
        rt.pointer_down(fx + fw / 2.0, fy + fh / 2.0);
        rt.pointer_up(fx + fw / 2.0, fy + fh / 2.0);
        settle(&mut rt);

        let fork_req = req_rx.try_recv().expect("expected ForkSession request");
        assert!(matches!(
            fork_req,
            AgentRequest::ForkSession {
                cursor_id: Some(ref cid),
                ..
            } if cid == "cur-u1"
        ));

        let ([rx, ry, rw, rh], _) = rt
            .presented(&rewind_key)
            .expect("per-entry rewind button rendered");
        rt.pointer_move(rx + rw / 2.0, ry + rh / 2.0);
        rt.pointer_down(rx + rw / 2.0, ry + rh / 2.0);
        rt.pointer_up(rx + rw / 2.0, ry + rh / 2.0);
        settle(&mut rt);

        let rewind_req = req_rx.try_recv().expect("expected RewindSession request");
        assert!(matches!(
            rewind_req,
            AgentRequest::RewindSession { ref cursor_id, .. } if cursor_id == "cur-u1"
        ));
    }

    #[test]
    fn agent_audio_chunk_renders_audio_card_with_play_and_save() {
        use agentpool_core::speech::encode_wav_pcm16;
        use agentpool_core::thread::{AssistantChunk, ThreadEntry};

        fn b64(bytes: &[u8]) -> String {
            const TBL: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
            for chunk in bytes.chunks(3) {
                let n = ((chunk[0] as u32) << 16)
                    | ((*chunk.get(1).unwrap_or(&0) as u32) << 8)
                    | (*chunk.get(2).unwrap_or(&0) as u32);
                out.push(TBL[((n >> 18) & 63) as usize] as char);
                out.push(TBL[((n >> 12) & 63) as usize] as char);
                out.push(if chunk.len() > 1 {
                    TBL[((n >> 6) & 63) as usize] as char
                } else {
                    '='
                });
                out.push(if chunk.len() > 2 {
                    TBL[(n & 63) as usize] as char
                } else {
                    '='
                });
            }
            out
        }

        let mut rt = make_runtime(demo::scene_full);
        let sid = rt
            .state
            .active_session()
            .thread
            .session_id()
            .unwrap()
            .to_string();
        let wav = encode_wav_pcm16(&vec![0i16; 16_000], 16_000, 1);
        let wav_b64 = b64(&wav);
        let mp3_b64 = b64(b"ID3-fake-mp3-payload");

        rt.update(move |s, _| {
            s.handle_agent_events_for(
                1,
                vec![
                    AgentEvent::SessionEvent {
                        session_id: sid.clone(),
                        event: Box::new(AgentEvent::AgentAudioChunk {
                            message_id: "a-wav".into(),
                            mime_type: "audio/wav".into(),
                            data_base64: wav_b64,
                        }),
                    },
                    AgentEvent::SessionEvent {
                        session_id: sid,
                        event: Box::new(AgentEvent::AgentAudioChunk {
                            message_id: "a-mp3".into(),
                            mime_type: "audio/mpeg".into(),
                            data_base64: mp3_b64,
                        }),
                    },
                ],
            );
        });
        settle(&mut rt);

        let entries = rt.state.active_session().thread.entries();
        let entry_ix = entries.len() - 1;
        let (wav_cix, wav_key, mp3_cix, mp3_key) = match &entries[entry_ix] {
            ThreadEntry::Assistant(msg) => {
                let n = msg.chunks.len();
                let (wav_cix, wav_key) = match &msg.chunks[n - 2] {
                    AssistantChunk::Audio { audio_key, .. } => (n - 2, *audio_key),
                    other => panic!("expected wav audio chunk, got {other:?}"),
                };
                let (mp3_cix, mp3_key) = match &msg.chunks[n - 1] {
                    AssistantChunk::Audio { audio_key, .. } => (n - 1, *audio_key),
                    other => panic!("expected mp3 audio chunk, got {other:?}"),
                };
                (wav_cix, wav_key, mp3_cix, mp3_key)
            }
            other => panic!("expected Assistant entry, got {other:?}"),
        };

        assert!(
            rt.presented(&format!("chunk-aud-{entry_ix}-{wav_cix}"))
                .is_some(),
            "WAV audio card rendered"
        );
        assert!(
            rt.presented(&format!("aud-play-{wav_key}")).is_some(),
            "Play button rendered for PCM WAV"
        );
        assert!(
            rt.presented(&format!("aud-save-{wav_key}")).is_some(),
            "Save button rendered for PCM WAV"
        );
        assert!(
            rt.presented(&format!("chunk-aud-{entry_ix}-{mp3_cix}"))
                .is_some(),
            "MP3 audio card rendered"
        );
        assert!(
            rt.presented(&format!("aud-play-{mp3_key}")).is_none(),
            "Play button omitted for non-WAV audio"
        );
        assert!(
            rt.presented(&format!("aud-save-{mp3_key}")).is_some(),
            "Save button rendered for non-WAV audio"
        );
    }
}
