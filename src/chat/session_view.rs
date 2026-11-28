//! Per-session UI & thread state (`OpenSession`).
//!
//! Each open ACP v2 session owns its own [`AcpThread`], composer draft (`TextareaState`,
//! attached files, selected skills), follow-up [`MessageQueue`], [`EntryViewState`],
//! cached [`DiffState`]s, config dropdowns, active elicitation, [`MessageScrollerState`],
//! subagent inspection pointer, and unread badge so switching between open sessions is
//! instantaneous and preserves background streaming & unsent drafts.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::{
    AppContext as _, Context, Entity, Image, ImageFormat, SharedString, Subscription, Window,
    component::{
        IndexPath,
        diff::{DiffFile, DiffState},
        input::{InputEvent, InputState, TextareaState},
        message_scroller::MessageScrollerState,
        questionnaire::{QuestionnaireEvent, QuestionnaireState},
        select::{SelectEvent, SelectState},
    },
};

use crate::{
    chat::{ChatAI, ConnectionId},
    services::agent::{
        AgentRequest, ConfigOptionKindUi, ConfigOptionUi, ConfigOptionValueUi,
        ElicitationDecision, ElicitationModeUi, SessionCapabilitiesInfo,
    },
    thread::{
        AcpThread, MessageQueue, PromptHistory, ThreadChange, ThreadEntry, TranscriptSearchMatch,
        search_thread_entries,
    },
    ui::{
        EntryViewState,
        composer::{active_at_file_matches, active_slash_matches},
        elicitation::{create_elicitation_questionnaire, submission_to_values},
    },
};

type ConfigSelectEntry = (Entity<SelectState<Vec<SharedString>>>, Subscription);

/// Complete frontend + headless state for one open ACP v2 top-level session.
pub(crate) struct OpenSession {
    pub(crate) connection_id: ConnectionId,
    pub(crate) session_id: Option<String>,
    pub(crate) thread: Entity<AcpThread>,
    pub(crate) text_input: Entity<TextareaState>,
    pub(crate) _text_input_sub: Subscription,
    pub(crate) attached_files: Vec<PathBuf>,
    pub(crate) selected_skills: Vec<String>,
    pub(crate) slash_autocomplete_dismissed: bool,
    pub(crate) at_autocomplete_dismissed: bool,
    pub(crate) prompt_history: PromptHistory,
    pub(crate) history_applying: bool,
    pub(crate) message_queue: MessageQueue,
    pub(crate) entry_view_state: EntryViewState,
    pub(crate) diff_states: HashMap<String, (String, Entity<DiffState>)>,
    /// Decoded GPUI `Image` cache keyed by `AssistantChunk::Image::image_key`.
    pub(crate) image_cache: RefCell<HashMap<u64, Arc<Image>>>,
    pub(crate) active_elicitation: Option<(u64, Entity<QuestionnaireState>, Subscription)>,
    pub(crate) config_selects: HashMap<String, ConfigSelectEntry>,
    pub(crate) scroller: Entity<MessageScrollerState>,
    /// Currently inspected subagent `session_id` (`None` = this root session).
    pub(crate) viewed_subagent_id: Option<String>,
    pub(crate) plan_expanded: bool,
    /// True when new transcript output arrived while this session was not focused.
    pub(crate) has_unread: bool,
    /// In-transcript search state (`Cmd/Ctrl+F`).
    pub(crate) search_open: bool,
    pub(crate) search_input: Entity<InputState>,
    pub(crate) _search_input_sub: Subscription,
    pub(crate) search_query: String,
    pub(crate) search_matches: Vec<TranscriptSearchMatch>,
    pub(crate) search_cursor: usize,
}

impl OpenSession {
    pub(crate) fn new(
        connection_id: ConnectionId,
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
                    let has_at = {
                        let session = this.active_session_mut();
                        session.slash_autocomplete_dismissed = false;
                        session.at_autocomplete_dismissed = false;
                        if !session.history_applying {
                            session.prompt_history.reset_cursor();
                        }
                        session.text_input.read(cx).text().to_string().contains('@')
                    };
                    if has_at {
                        this.ensure_workspace_files_scanned(cx);
                    }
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
                        if let Some((at_pos, file_matches)) = active_at_file_matches(this, cx)
                            && let Some(top_file) = file_matches.first()
                        {
                            this.select_at_file_mention(at_pos, top_file.clone(), window, cx);
                            return;
                        }
                    }
                    this.submit_prompt(window, cx);
                }
                _ => {}
            },
        );

        let search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Find in transcript..."));
        let search_input_sub = cx.subscribe_in(
            &search_input,
            window,
            |this, entity, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => {
                    let query = entity.read(cx).value().to_string();
                    this.update_transcript_search_query(query, cx);
                }
                InputEvent::PressEnter { shift, .. } => {
                    this.step_transcript_search(!*shift, cx);
                }
                _ => {}
            },
        );

        Self {
            connection_id,
            session_id,
            thread,
            text_input,
            _text_input_sub: text_input_sub,
            attached_files: Vec::new(),
            selected_skills: Vec::new(),
            slash_autocomplete_dismissed: false,
            at_autocomplete_dismissed: false,
            prompt_history: PromptHistory::default(),
            history_applying: false,
            message_queue: MessageQueue::default(),
            entry_view_state: EntryViewState::new(),
            diff_states: HashMap::new(),
            image_cache: RefCell::new(HashMap::new()),
            active_elicitation: None,
            config_selects: HashMap::new(),
            scroller,
            viewed_subagent_id: None,
            plan_expanded: true,
            has_unread: false,
            search_open: false,
            search_input,
            _search_input_sub: search_input_sub,
            search_query: String::new(),
            search_matches: Vec::new(),
            search_cursor: 0,
        }
    }

    /// Recompute `search_matches` against the currently viewed thread, clamping `search_cursor`.
    pub(crate) fn refresh_search_matches(&mut self, cx: &gpui_kit::App) {
        if !self.search_open || self.search_query.trim().is_empty() {
            self.search_matches.clear();
            self.search_cursor = 0;
            return;
        }
        let prev_entry_ix = self.active_search_entry_ix();
        let root = self.thread.read(cx);
        let viewed = self.viewed_thread(root);
        self.search_matches = search_thread_entries(viewed, &self.search_query);
        if self.search_matches.is_empty() {
            self.search_cursor = 0;
        } else if let Some(prev) = prev_entry_ix
            && let Some(pos) = self.search_matches.iter().position(|m| m.entry_ix == prev)
        {
            self.search_cursor = pos;
        } else {
            self.search_cursor = self.search_cursor.min(self.search_matches.len() - 1);
        }
    }

    pub(crate) fn active_search_entry_ix(&self) -> Option<usize> {
        self.search_matches
            .get(self.search_cursor)
            .map(|m| m.entry_ix)
    }

    /// If search is active and `entry_ix` matches, returns `Some((hit_count, is_active_match))`.
    pub(crate) fn entry_search_match(&self, entry_ix: usize) -> Option<(usize, bool)> {
        if !self.search_open || self.search_matches.is_empty() {
            return None;
        }
        let pos = self
            .search_matches
            .iter()
            .position(|m| m.entry_ix == entry_ix)?;
        Some((self.search_matches[pos].count, pos == self.search_cursor))
    }

    pub(crate) fn viewed_scope_key(&self) -> &str {
        self.viewed_subagent_id.as_deref().unwrap_or("")
    }

    /// Return a cached `Arc<Image>` for an inline assistant image chunk, decoding/allocating once.
    pub(crate) fn cached_image(
        &self,
        image_key: u64,
        mime_type: &str,
        decoded_bytes: Option<&[u8]>,
    ) -> Option<Arc<Image>> {
        if let Some(existing) = self.image_cache.borrow().get(&image_key) {
            return Some(Arc::clone(existing));
        }
        let bytes = decoded_bytes.filter(|b| !b.is_empty())?;
        let fmt = match mime_type.to_ascii_lowercase().as_str() {
            "image/png" => ImageFormat::Png,
            "image/jpeg" | "image/jpg" => ImageFormat::Jpeg,
            "image/gif" => ImageFormat::Gif,
            "image/webp" => ImageFormat::Webp,
            "image/svg+xml" => ImageFormat::Svg,
            _ => return None,
        };
        let image = Arc::new(Image::from_bytes(fmt, bytes.to_vec()));
        self.image_cache
            .borrow_mut()
            .insert(image_key, Arc::clone(&image));
        Some(image)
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
        self.image_cache.borrow_mut().clear();
        self.active_elicitation = None;
        self.viewed_subagent_id = None;
        self.selected_skills.clear();
        self.message_queue.clear();
        self.has_unread = false;
        self.search_matches.clear();
        self.search_cursor = 0;
        self.scroller.update(cx, |s, cx| s.reset(0, cx));
    }

    pub(crate) fn sync_tool_diff_state(&mut self, change: &ThreadChange, cx: &mut Context<ChatAI>) {
        let indices: Vec<usize> = match change {
            ThreadChange::Appended(range) => range.clone().collect(),
            ThreadChange::Updated(ix) => vec![*ix],
            _ => return,
        };
        self.sync_tool_diff_indices(&indices, cx);
    }

    pub(crate) fn sync_tool_diff_indices(
        &mut self,
        indices: &[usize],
        cx: &mut Context<ChatAI>,
    ) {
        if indices.is_empty() {
            return;
        }
        let diffs_to_sync: Vec<(String, Option<String>)> = {
            let root = self.thread.read(cx);
            let thread = self.viewed_thread(root);
            indices
                .iter()
                .filter_map(|&ix| match thread.entries().get(ix) {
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
        match change {
            ThreadChange::Reset => {
                self.sync_scroller_batch(true, None, &[], extra_remeasure, expected_len, cx);
            }
            ThreadChange::Appended(range) => {
                self.sync_scroller_batch(
                    false,
                    Some(range),
                    &[],
                    extra_remeasure,
                    expected_len,
                    cx,
                );
            }
            ThreadChange::Updated(ix) => {
                self.sync_scroller_batch(false, None, &[ix], extra_remeasure, expected_len, cx);
            }
            ThreadChange::None | ThreadChange::StateOnly => {
                self.sync_scroller_batch(false, None, &[], extra_remeasure, expected_len, cx);
            }
        }
    }

    pub(crate) fn sync_scroller_batch(
        &mut self,
        reset: bool,
        appended: Option<Range<usize>>,
        updated_indices: &[usize],
        extra_remeasure: &[usize],
        expected_len: usize,
        cx: &mut Context<ChatAI>,
    ) {
        self.scroller.update(cx, |scroller, cx| {
            if reset {
                scroller.reset(expected_len, cx);
                return;
            }

            if let Some(ref range) = appended
                && !range.is_empty()
            {
                scroller.append(range.len(), cx);
            }

            if scroller.item_count() != expected_len {
                scroller.reset(expected_len, cx);
                return;
            }

            let count = scroller.item_count();
            let mut to_remeasure: Vec<usize> = updated_indices
                .iter()
                .chain(extra_remeasure.iter())
                .copied()
                .filter(|&ix| {
                    ix < count && !appended.as_ref().is_some_and(|r| r.contains(&ix))
                })
                .collect();
            to_remeasure.sort_unstable();
            to_remeasure.dedup();

            // Coalesce contiguous indices into range calls.
            let mut idx = 0;
            while idx < to_remeasure.len() {
                let start = to_remeasure[idx];
                let mut end = start + 1;
                while idx + 1 < to_remeasure.len() && to_remeasure[idx + 1] == end {
                    idx += 1;
                    end += 1;
                }
                scroller.remeasure_items(start..end, cx);
                idx += 1;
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
                let sub_conn_id = self.connection_id;
                let sub_sid = target_sid.clone();
                let sub = cx.subscribe_in(
                    &select_state,
                    window,
                    move |this, entity, event: &SelectEvent<Vec<SharedString>>, _window, cx| {
                        if let SelectEvent::Confirm(Some(selected_name)) = event {
                            let selected_row = entity.read(cx).selected_index(cx).map(|ix| ix.row);
                            let matched_value = this
                                .connection_by_id(sub_conn_id)
                                .map(|conn| conn.session_for_id(sub_sid.as_deref()))
                                .and_then(|session| {
                                    session
                                        .thread
                                        .read(cx)
                                        .config_options()
                                        .iter()
                                        .find(|o| o.id == config_id)
                                        .and_then(|o| match &o.kind {
                                            ConfigOptionKindUi::Select { options, .. } => {
                                                selected_row
                                                    .and_then(|row| options.get(row))
                                                    .or_else(|| {
                                                        options.iter().find(|item| {
                                                            item.name == selected_name.as_ref()
                                                        })
                                                    })
                                                    .map(|item| item.value.clone())
                                            }
                                            ConfigOptionKindUi::Boolean { .. } => None,
                                        })
                                });
                            if let Some(value_id) = matched_value
                                && let Some(conn) = this.connection_by_id(sub_conn_id)
                            {
                                conn.record_outgoing(
                                    "session/set_config_option",
                                    format!("{config_id}={value_id}"),
                                    cx,
                                );
                                let _ = conn.send(AgentRequest::SetConfigOption {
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
