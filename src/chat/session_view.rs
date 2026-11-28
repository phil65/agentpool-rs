//! Per-session UI & thread state (`OpenSession`).
//!
//! Each open ACP v2 session owns its own [`AcpThread`], composer draft (`TextareaState`,
//! attached files, selected skills), follow-up [`MessageQueue`], [`EntryViewState`],
//! cached [`DiffState`]s, config dropdowns, active elicitation, [`MessageScrollerState`],
//! subagent inspection pointer, and unread badge so switching between open sessions is
//! instantaneous and preserves background streaming & unsent drafts.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use gpui_kit::{
    AppContext as _, Context, Entity, SharedString, Subscription, Window,
    component::{
        IndexPath,
        diff::{DiffFile, DiffState},
        input::{InputEvent, TextareaState},
        message_scroller::MessageScrollerState,
        questionnaire::{QuestionnaireEvent, QuestionnaireState},
        select::{SelectEvent, SelectState},
    },
};

use crate::{
    chat::ChatAI,
    services::agent::{
        AgentRequest, ConfigOptionKindUi, ConfigOptionUi, ConfigOptionValueUi,
        ElicitationDecision, ElicitationModeUi, SessionCapabilitiesInfo,
    },
    thread::{AcpThread, MessageQueue, ThreadChange, ThreadEntry},
    ui::{
        EntryViewState,
        composer::active_slash_matches,
        elicitation::{create_elicitation_questionnaire, submission_to_values},
    },
};

/// Complete frontend + headless state for one open ACP v2 top-level session.
pub(crate) struct OpenSession {
    #[allow(dead_code)]
    pub(crate) session_id: Option<String>,
    pub(crate) thread: Entity<AcpThread>,
    pub(crate) text_input: Entity<TextareaState>,
    pub(crate) _text_input_sub: Subscription,
    pub(crate) attached_files: Vec<PathBuf>,
    pub(crate) selected_skills: Vec<String>,
    pub(crate) slash_autocomplete_dismissed: bool,
    pub(crate) message_queue: MessageQueue,
    pub(crate) entry_view_state: EntryViewState,
    pub(crate) diff_states: HashMap<String, (String, Entity<DiffState>)>,
    pub(crate) active_elicitation: Option<(u64, Entity<QuestionnaireState>, Subscription)>,
    pub(crate) config_selects:
        HashMap<String, (Entity<SelectState<Vec<SharedString>>>, Subscription)>,
    pub(crate) scroller: Entity<MessageScrollerState>,
    /// Currently inspected subagent `session_id` (`None` = this root session).
    pub(crate) viewed_subagent_id: Option<String>,
    pub(crate) plan_expanded: bool,
    /// True when new transcript output arrived while this session was not focused.
    pub(crate) has_unread: bool,
}

impl OpenSession {
    pub(crate) fn new(
        session_id: Option<String>,
        capabilities: Option<SessionCapabilitiesInfo>,
        window: &mut Window,
        cx: &mut Context<ChatAI>,
    ) -> Self {
        let scroller = cx.new(|cx| MessageScrollerState::new(0, cx));
        let thread = cx.new(|_cx| {
            let mut t = AcpThread::new();
            if let Some(caps) = capabilities {
                t.set_capabilities(caps);
            }
            if let Some(sid) = session_id.clone() {
                t.set_session_id(Some(sid));
            }
            t
        });

        let text_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 4)
                .soft_wrap(true)
                .submit_on_enter(true)
                .placeholder("Ask the ACP agent anything... (Enter to send, Shift+Enter for newline)")
        });

        let text_input_sub = cx.subscribe_in(
            &text_input,
            window,
            |this, _entity, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.active_session_mut().slash_autocomplete_dismissed = false;
                    cx.notify();
                }
                InputEvent::PressEnter { secondary, shift } => {
                    if *shift {
                        return;
                    }
                    if !secondary {
                        let matches = active_slash_matches(this, cx);
                        if let Some(top) = matches.first() {
                            let cmd = top.clone();
                            this.select_available_command(&cmd, window, cx);
                            return;
                        }
                    }
                    this.submit_prompt(window, cx);
                }
                _ => {}
            },
        );

        Self {
            session_id,
            thread,
            text_input,
            _text_input_sub: text_input_sub,
            attached_files: Vec::new(),
            selected_skills: Vec::new(),
            slash_autocomplete_dismissed: false,
            message_queue: MessageQueue::default(),
            entry_view_state: EntryViewState::new(),
            diff_states: HashMap::new(),
            active_elicitation: None,
            config_selects: HashMap::new(),
            scroller,
            viewed_subagent_id: None,
            plan_expanded: true,
            has_unread: false,
        }
    }

    pub(crate) fn viewed_thread<'a>(&self, root: &'a AcpThread) -> &'a AcpThread {
        self.viewed_subagent_id
            .as_deref()
            .and_then(|sid| root.find_thread(sid))
            .unwrap_or(root)
    }

    pub(crate) fn needs_user_attention(&self, cx: &gpui_kit::App) -> bool {
        let t = self.thread.read(cx);
        t.requires_action()
            || !t.pending_permissions().is_empty()
            || !t.pending_elicitations().is_empty()
    }

    pub(crate) fn reset_ui_caches(&mut self, cx: &mut Context<ChatAI>) {
        self.entry_view_state.reset();
        self.diff_states.clear();
        self.active_elicitation = None;
        self.viewed_subagent_id = None;
        self.selected_skills.clear();
        self.message_queue.clear();
        self.has_unread = false;
        self.scroller.update(cx, |s, cx| s.reset(0, cx));
    }

    pub(crate) fn sync_tool_diff_state(&mut self, change: &ThreadChange, cx: &mut Context<ChatAI>) {
        let indices: Vec<usize> = match change {
            ThreadChange::Appended(range) => range.clone().collect(),
            ThreadChange::Updated(ix) => vec![*ix],
            _ => return,
        };

        let diffs_to_sync: Vec<(String, Option<String>)> = {
            let root = self.thread.read(cx);
            let thread = self.viewed_thread(root);
            indices
                .into_iter()
                .filter_map(|ix| match thread.entries().get(ix) {
                    Some(ThreadEntry::ToolCall(tc)) => {
                        Some((tc.id.clone(), tc.combined_diff_patch()))
                    }
                    _ => None,
                })
                .collect()
        };

        for (tool_id, patch) in diffs_to_sync {
            let Some(patch_text) = patch else {
                self.diff_states.remove(&tool_id);
                continue;
            };
            if self
                .diff_states
                .get(&tool_id)
                .is_some_and(|(cached, _)| cached == &patch_text)
            {
                continue;
            }
            if let Ok(files) = DiffFile::parse(&patch_text)
                && !files.is_empty()
            {
                let entity = cx.new(|cx| DiffState::new(files, cx));
                self.diff_states.insert(tool_id, (patch_text, entity));
            } else {
                self.diff_states.remove(&tool_id);
            }
        }
    }

    pub(crate) fn sync_scroller(
        &mut self,
        change: ThreadChange,
        extra_remeasure: &[usize],
        expected_len: usize,
        cx: &mut Context<ChatAI>,
    ) {
        self.scroller.update(cx, |scroller, cx| {
            let mut skip_range: Option<std::ops::Range<usize>> = None;
            match change {
                ThreadChange::None | ThreadChange::StateOnly => {}
                ThreadChange::Appended(range) => {
                    scroller.append(range.len(), cx);
                    skip_range = Some(range);
                }
                ThreadChange::Updated(ix) => {
                    if ix < scroller.item_count() {
                        scroller.remeasure_items(ix..ix + 1, cx);
                    }
                    skip_range = Some(ix..ix + 1);
                }
                ThreadChange::Reset => {
                    scroller.reset(expected_len, cx);
                    return;
                }
            }

            if scroller.item_count() != expected_len {
                scroller.reset(expected_len, cx);
                return;
            }
            let count = scroller.item_count();
            for &ix in extra_remeasure {
                let already_covered = skip_range.as_ref().is_some_and(|r| r.contains(&ix));
                if ix < count && !already_covered {
                    scroller.remeasure_items(ix..ix + 1, cx);
                }
            }
        });
    }

    pub(crate) fn sync_active_elicitation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<ChatAI>,
    ) {
        let front = self.thread.read(cx).pending_elicitations().first().cloned();
        let Some(elicit) = front else {
            self.active_elicitation = None;
            return;
        };

        if self
            .active_elicitation
            .as_ref()
            .is_some_and(|(id, _, _)| *id == elicit.request_id)
        {
            return;
        }

        self.active_elicitation = None;
        let Some(state) = create_elicitation_questionnaire(&elicit, window, cx) else {
            return;
        };

        let request_id = elicit.request_id;
        let fields = match &elicit.mode {
            ElicitationModeUi::Form { fields, .. } => fields.clone(),
            ElicitationModeUi::Url { .. } => Vec::new(),
        };

        let sub = cx.subscribe_in(
            &state,
            window,
            move |this, _entity, event: &QuestionnaireEvent, window, cx| {
                if let QuestionnaireEvent::Submit(submission) = event {
                    let values = submission_to_values(&fields, submission);
                    this.respond_elicitation(
                        request_id,
                        ElicitationDecision::Accept(values),
                        window,
                        cx,
                    );
                }
            },
        );

        self.active_elicitation = Some((request_id, state, sub));
    }

    pub(crate) fn apply_config_options(
        &mut self,
        options: Vec<ConfigOptionUi>,
        window: &mut Window,
        cx: &mut Context<ChatAI>,
    ) {
        let mut active_select_ids = HashSet::new();
        let target_sid = self.session_id.clone();

        for opt in options {
            let ConfigOptionKindUi::Select {
                current_value,
                options: items,
            } = opt.kind
            else {
                continue;
            };
            active_select_ids.insert(opt.id.clone());

            let labels: Vec<SharedString> = items
                .iter()
                .map(|o| SharedString::from(o.name.clone()))
                .collect();
            let selected_ix = items
                .iter()
                .position(|o| o.value == current_value)
                .map(IndexPath::new);

            if let Some((select_state, _)) = self.config_selects.get(&opt.id) {
                select_state.update(cx, |state, cx| {
                    state.set_items(labels, window, cx);
                    state.set_selected_index(selected_ix, window, cx);
                });
            } else {
                let select_state =
                    cx.new(|cx| SelectState::new(labels, selected_ix, window, cx));
                let config_id = opt.id.clone();
                let sub_sid = target_sid.clone();
                let sub = cx.subscribe_in(
                    &select_state,
                    window,
                    move |this, _entity, event: &SelectEvent<Vec<SharedString>>, _window, cx| {
                        if let SelectEvent::Confirm(Some(selected_name)) = event {
                            let matched_value = this
                                .session_for_id(sub_sid.as_deref())
                                .thread
                                .read(cx)
                                .config_options()
                                .iter()
                                .find(|o| o.id == config_id)
                                .and_then(|o| match &o.kind {
                                    ConfigOptionKindUi::Select { options, .. } => options
                                        .iter()
                                        .find(|item| item.name == selected_name.as_ref())
                                        .map(|item| item.value.clone()),
                                    ConfigOptionKindUi::Boolean { .. } => None,
                                });
                            if let Some(value_id) = matched_value {
                                this.record_outgoing(
                                    "session/set_config_option",
                                    format!("{config_id}={value_id}"),
                                    cx,
                                );
                                let _ = this.active_connection().send(AgentRequest::SetConfigOption {
                                    session_id: sub_sid.clone(),
                                    config_id: config_id.clone(),
                                    value: ConfigOptionValueUi::Id(value_id),
                                });
                            }
                        }
                    },
                );
                self.config_selects.insert(opt.id, (select_state, sub));
            }
        }

        self.config_selects
            .retain(|id, _| active_select_ids.contains(id));
    }
}
