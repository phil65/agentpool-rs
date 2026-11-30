//! Dockable workspace panels built on `gpui_kit::component::dock` (`DockArea` + `DockSkin`).
//!
//! - [`SidebarPanel`] (`DockPlacement::Left`): Agents & directory-grouped Sessions sidebar
//! - [`SessionPanel`] (`DockPlacement::Center`): Primary session pane or Pinned side-by-side
//!   session / subagent split pane with independent scroll & quick-reply composer
//! - [`DebugLogPanel`] (`DockPlacement::Bottom`): Live ACP JSON-RPC protocol inspector dock
//! - [`FileViewerPanel`] (`DockPlacement::Right`): Docked read-only syntax-highlighted `Editor`
//!   for clicked tool-call files and `SKILL.md` inspection

use std::path::PathBuf;

use gpui_kit::{
    App, AppContext as _, ClipboardItem, Context, Entity, EntityId, EventEmitter, FocusHandle,
    Focusable, InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _,
    WeakEntity, Window,
    base::input::Position,
    component::{
        ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
        alert::Alert,
        button::*,
        dock::{BasePanel, Panel, PanelControl, PanelEvent, TabGroup},
        h_flex,
        input::{Editor, EditorState, Input, InputEvent, InputState, Textarea, TextareaState},
        label::Label,
        message_scroller::{MessageScroller, MessageScrollerState},
        scroll::ScrollableElement as _,
        spinner::Spinner,
        tag::Tag,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};

use crate::{
    chat::{ChatAI, ConnectionId, PinnedPaneKey},
    thread::{DebugDirection, DebugLogFilter},
    ui::{
        file_viewer::{language_for_path, load_file_preview},
        sidebar::render_sessions_sidebar,
        transcript::render_entry_for_pane,
    },
};

/// Observation of an entity whose identity follows the workspace (the thread a session pane
/// shows, the active connection's debug log), re-pointed whenever `ChatAI` notifies.
///
/// `ChatAI` only notifies for workspace-level changes; streaming content notifies just the
/// thread (and log) entities, so a pane must observe the one it displays to redraw.
#[derive(Default)]
struct FollowedEntity {
    current: Option<EntityId>,
    _subscription: Option<Subscription>,
}

impl FollowedEntity {
    fn follow<V: 'static, T: 'static>(
        &mut self,
        entity: Option<Entity<T>>,
        cx: &mut Context<V>,
        on_notify: impl FnMut(&mut V, Entity<T>, &mut Context<V>) + 'static,
    ) {
        let id = entity.as_ref().map(|e| e.entity_id());
        if id == self.current {
            return;
        }
        self.current = id;
        self._subscription = entity.map(|e| cx.observe(&e, on_notify));
    }
}

// ---------------------------------------------------------------------------
// SidebarPanel (DockPlacement::Left)
// ---------------------------------------------------------------------------

pub(crate) struct SidebarPanel {
    chat: Entity<ChatAI>,
    focus_handle: FocusHandle,
}

impl SidebarPanel {
    pub(crate) fn new(chat: Entity<ChatAI>, cx: &mut Context<Self>) -> Self {
        cx.observe(&chat, |_, _, cx| cx.notify()).detach();
        Self {
            chat,
            focus_handle: cx.focus_handle(),
        }
    }
}

impl EventEmitter<PanelEvent> for SidebarPanel {}

impl Focusable for SidebarPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for SidebarPanel {
    fn panel_name(&self) -> &'static str {
        "sidebar"
    }

    fn closable(&self, _cx: &App) -> bool {
        false
    }

    fn zoomable(&self, _cx: &App) -> bool {
        false
    }
}

impl Panel for SidebarPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        "Sessions"
    }

    fn zoom_control(&self, _cx: &App) -> Option<PanelControl> {
        None
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }

    fn title_bar(&self, _cx: &App) -> bool {
        false
    }
}

impl Render for SidebarPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sidebar = self
            .chat
            .update(cx, |chat, chat_cx| render_sessions_sidebar(chat, chat_cx));
        div().size_full().min_w_0().min_h_0().child(sidebar)
    }
}

// ---------------------------------------------------------------------------
// SessionPanel (DockPlacement::Center — Primary or Pinned split/tab pane)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionPaneTarget {
    /// Tracks the workspace's active connection & active session (single-pane default).
    Primary,
    /// Pinned to a specific `(conn_id, session_id)` and optional `subagent_id` for
    /// side-by-side multi-session, multi-agent, or parent + subagent inspection.
    Pinned {
        pane_uid: u64,
        conn_id: ConnectionId,
        session_id: String,
        subagent_id: Option<String>,
    },
}

pub(crate) struct SessionPanel {
    chat: Entity<ChatAI>,
    target: SessionPaneTarget,
    focus_handle: FocusHandle,
    tab_group: Option<WeakEntity<TabGroup>>,
    /// Independent virtualized scroll state for pinned panes.
    pinned_scroller: Option<Entity<MessageScrollerState>>,
    /// Dedicated quick-reply textarea for top-level pinned session panes.
    pinned_input: Option<Entity<TextareaState>>,
    last_pinned_item_count: usize,
    /// The thread entity this pane displays (redraws on streaming content).
    followed_thread: FollowedEntity,
}

impl SessionPanel {
    pub(crate) fn new_primary(chat: Entity<ChatAI>, cx: &mut Context<Self>) -> Self {
        cx.observe(&chat, |this, _, cx| {
            this.follow_displayed_thread(cx);
            cx.notify();
            if let Some(group) = &this.tab_group {
                let _ = group.update(cx, |_, cx| cx.notify());
            }
        })
        .detach();
        Self {
            chat,
            target: SessionPaneTarget::Primary,
            focus_handle: cx.focus_handle(),
            tab_group: None,
            pinned_scroller: None,
            pinned_input: None,
            last_pinned_item_count: 0,
            followed_thread: FollowedEntity::default(),
        }
    }

    /// Point [`Self::followed_thread`] at the thread this pane currently displays.
    fn follow_displayed_thread(&mut self, cx: &mut Context<Self>) {
        let thread = {
            let chat = self.chat.read(cx);
            match &self.target {
                SessionPaneTarget::Primary => Some(chat.active_thread_entity().clone()),
                SessionPaneTarget::Pinned {
                    conn_id,
                    session_id,
                    ..
                } => chat.thread_entity_for(*conn_id, Some(session_id.as_str())),
            }
        };
        self.followed_thread.follow(thread, cx, |this, _, cx| {
            let chat = this.chat.clone();
            this.sync_pinned_scroller(&chat, cx);
            cx.notify();
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_pinned(
        chat: Entity<ChatAI>,
        pane_uid: u64,
        conn_id: ConnectionId,
        session_id: String,
        subagent_id: Option<String>,
        initial_count: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let scroller = cx.new(|cx| MessageScrollerState::new(initial_count, cx));
        let quick_input = subagent_id.is_none().then(|| {
            cx.new(|cx| {
                TextareaState::new(window, cx).auto_grow(1, 4).placeholder(
                    "Send prompt to this session... (Enter to send, Shift+Enter for newline)",
                )
            })
        });

        cx.observe(&chat, |this, chat, cx| {
            this.follow_displayed_thread(cx);
            this.sync_pinned_scroller(&chat, cx);
            cx.notify();
            if let Some(group) = &this.tab_group {
                let _ = group.update(cx, |_, cx| cx.notify());
            }
        })
        .detach();

        Self {
            chat,
            target: SessionPaneTarget::Pinned {
                pane_uid,
                conn_id,
                session_id,
                subagent_id,
            },
            focus_handle: cx.focus_handle(),
            tab_group: None,
            pinned_scroller: Some(scroller),
            pinned_input: quick_input,
            last_pinned_item_count: initial_count,
            followed_thread: FollowedEntity::default(),
        }
    }

    fn sync_pinned_scroller(&mut self, chat: &Entity<ChatAI>, cx: &mut Context<Self>) {
        let SessionPaneTarget::Pinned {
            conn_id,
            ref session_id,
            ref subagent_id,
            ..
        } = self.target
        else {
            return;
        };
        let Some(scroller) = &self.pinned_scroller else {
            return;
        };
        let new_count = chat
            .read(cx)
            .thread_entity_for(conn_id, Some(session_id.as_str()))
            .map(|entity| {
                let root = entity.read(cx);
                let viewed = match subagent_id.as_deref() {
                    Some(sub) => root.find_thread(sub).unwrap_or(root),
                    None => root,
                };
                viewed.entries().len()
            })
            .unwrap_or(0);

        if new_count != self.last_pinned_item_count {
            let prev = self.last_pinned_item_count;
            self.last_pinned_item_count = new_count;
            scroller.update(cx, |s, cx| {
                if new_count > prev {
                    s.append(new_count - prev, cx);
                } else {
                    s.reset(new_count, cx);
                }
            });
        }
    }

    fn submit_pinned_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let SessionPaneTarget::Pinned {
            conn_id,
            ref session_id,
            subagent_id: None,
            ..
        } = self.target
        else {
            return;
        };
        let Some(input) = &self.pinned_input else {
            return;
        };
        let text = input.read(cx).text().to_string();
        let text = text.trim().to_string();
        if text.is_empty() {
            return;
        }
        input.update(cx, |ta, cx| ta.set_value("", window, cx));
        let sid = session_id.clone();
        self.chat.update(cx, |chat, cx| {
            chat.send_prompt_to_session(conn_id, sid, text, cx);
        });
    }

    fn pinned_metadata(&self, cx: &App) -> (String, String, bool, bool, bool) {
        let chat = self.chat.read(cx);
        match &self.target {
            SessionPaneTarget::Primary => {
                let conn = chat.active_connection();
                let title = conn
                    .active_session_id()
                    .and_then(|sid| conn.session_title_for(sid, cx))
                    .unwrap_or_else(|| conn.display_name());
                let running = conn.active_session().thread.read(cx).is_running();
                let req_action = conn.active_session().thread.read(cx).requires_action();
                (conn.display_name(), title, running, req_action, false)
            }
            SessionPaneTarget::Pinned {
                conn_id,
                session_id,
                subagent_id,
                ..
            } => {
                let Some(conn) = chat.connection_by_id(*conn_id) else {
                    return (
                        "Closed".to_string(),
                        session_id.clone(),
                        false,
                        false,
                        subagent_id.is_some(),
                    );
                };
                let agent = conn.display_name();
                let Some(session) = conn.open_sessions.get(session_id) else {
                    return (
                        agent,
                        session_id.clone(),
                        false,
                        false,
                        subagent_id.is_some(),
                    );
                };
                let root = session.thread.read(cx);
                if let Some(sub_sid) = subagent_id.as_deref() {
                    let (title, running, req_action) = root
                        .find_thread(sub_sid)
                        .map(|t| {
                            (
                                t.subagent_display_title(),
                                t.is_running(),
                                t.requires_action(),
                            )
                        })
                        .unwrap_or_else(|| (sub_sid.to_string(), false, false));
                    (agent, title, running, req_action, true)
                } else {
                    let title = conn
                        .session_title_for(session_id, cx)
                        .unwrap_or_else(|| session_id.chars().take(12).collect());
                    (
                        agent,
                        title,
                        root.is_running(),
                        root.requires_action(),
                        false,
                    )
                }
            }
        }
    }
}

impl EventEmitter<PanelEvent> for SessionPanel {}

impl Focusable for SessionPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for SessionPanel {
    fn panel_name(&self) -> &'static str {
        match &self.target {
            SessionPaneTarget::Primary => "session-primary",
            SessionPaneTarget::Pinned { .. } => "session-pinned",
        }
    }

    fn closable(&self, _cx: &App) -> bool {
        matches!(self.target, SessionPaneTarget::Pinned { .. })
    }

    fn zoomable(&self, _cx: &App) -> bool {
        true
    }

    fn on_added_to(
        &mut self,
        group: WeakEntity<TabGroup>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.tab_group = Some(group);
    }

    fn on_removed(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if let SessionPaneTarget::Pinned {
            conn_id,
            session_id,
            subagent_id,
            ..
        } = &self.target
        {
            let key = PinnedPaneKey {
                conn_id: *conn_id,
                session_id: session_id.clone(),
                subagent_id: subagent_id.clone(),
            };
            self.chat.update(cx, |chat, cx| {
                chat.on_pinned_pane_removed(&key, cx);
            });
        }
    }
}

impl Panel for SessionPanel {
    fn tab_name(&self, cx: &App) -> Option<SharedString> {
        let (_, title, _, _, _) = self.pinned_metadata(cx);
        Some(title.into())
    }

    fn title(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (agent, title, running, req_action, is_subagent) = self.pinned_metadata(cx);
        let id_suffix = match &self.target {
            SessionPaneTarget::Primary => "primary".to_string(),
            SessionPaneTarget::Pinned { pane_uid, .. } => format!("p{pane_uid}"),
        };
        let label = if matches!(self.target, SessionPaneTarget::Primary) {
            title
        } else {
            format!("{agent} · {title}")
        };
        h_flex()
            .items_center()
            .gap_1p5()
            .when(running && !req_action, |d| d.child(Spinner::new().xsmall()))
            .when(req_action, |d| {
                d.child(
                    Icon::new(IconName::CircleAlert)
                        .xsmall()
                        .text_color(cx.theme().warning),
                )
            })
            .when(!running && !req_action && is_subagent, |d| {
                d.child(
                    Icon::new(IconName::Bot)
                        .xsmall()
                        .text_color(cx.theme().muted_foreground),
                )
            })
            .child(
                Label::new(label)
                    .id(SharedString::from(format!("dock-tab-title-{id_suffix}")))
                    .text_xs(),
            )
    }

    fn toolbar_buttons(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Vec<Button>> {
        let SessionPaneTarget::Pinned {
            pane_uid,
            conn_id,
            ref session_id,
            ref subagent_id,
        } = self.target
        else {
            return None;
        };
        let chat = self.chat.clone();
        let focus_sid = session_id.clone();
        let focus_sub = subagent_id.clone();
        Some(vec![
            Button::new(SharedString::from(format!("pinned-focus-{pane_uid}")))
                .ghost()
                .xsmall()
                .cursor_pointer()
                .icon(Icon::new(IconName::ExternalLink))
                .tooltip("Focus this session in the primary pane")
                .on_click(move |_, _, cx| {
                    chat.update(cx, |c, cx| {
                        c.focus_pinned_target_in_primary(
                            conn_id,
                            &focus_sid,
                            focus_sub.clone(),
                            cx,
                        );
                    });
                }),
        ])
    }

    fn zoom_control(&self, _cx: &App) -> Option<PanelControl> {
        Some(PanelControl::Toolbar)
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }

    fn title_bar(&self, _cx: &App) -> bool {
        // Primary pane hides its title bar when alone so the single-pane workspace stays
        // zero-chrome; tabs appear automatically as soon as another tab joins its group.
        matches!(self.target, SessionPaneTarget::Pinned { .. })
    }
}

impl Render for SessionPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Panels are built while `ChatAI` is being updated, so the first follow happens here.
        self.follow_displayed_thread(cx);
        match &self.target {
            SessionPaneTarget::Primary => {
                let pane = self.chat.update(cx, |chat, chat_cx| {
                    chat.render_primary_session_pane(chat_cx)
                });
                div()
                    .id("dock-session-primary")
                    .test_support()
                    .size_full()
                    .min_w_0()
                    .min_h_0()
                    .child(pane)
            }
            SessionPaneTarget::Pinned {
                pane_uid,
                conn_id,
                session_id,
                subagent_id,
            } => {
                let pane_uid = *pane_uid;
                let conn_id = *conn_id;
                let session_id = session_id.clone();
                let subagent_id = subagent_id.clone();

                let (
                    agent_name,
                    title,
                    is_running,
                    req_action,
                    is_connected,
                    items_len,
                    can_cancel_sub,
                ) = {
                    let chat = self.chat.read(cx);
                    match chat.connection_by_id(conn_id) {
                        Some(conn) => {
                            let agent = conn.display_name();
                            let connected = conn.is_connected();
                            match conn.open_sessions.get(&session_id) {
                                Some(session) => {
                                    let root = session.thread.read(cx);
                                    if let Some(sub_sid) = subagent_id.as_deref() {
                                        let viewed = root.find_thread(sub_sid);
                                        let (t, r, ra, len, cc) = viewed
                                            .map(|v| {
                                                (
                                                    v.subagent_display_title(),
                                                    v.is_running(),
                                                    v.requires_action(),
                                                    v.entries().len(),
                                                    v.can_cancel(),
                                                )
                                            })
                                            .unwrap_or_else(|| {
                                                (sub_sid.to_string(), false, false, 0, false)
                                            });
                                        (agent, t, r, ra, connected, len, cc)
                                    } else {
                                        let t =
                                            conn.session_title_for(&session_id, cx).unwrap_or_else(
                                                || session_id.chars().take(12).collect(),
                                            );
                                        (
                                            agent,
                                            t,
                                            root.is_running(),
                                            root.requires_action(),
                                            connected,
                                            root.entries().len(),
                                            false,
                                        )
                                    }
                                }
                                None => {
                                    (agent, session_id.clone(), false, false, connected, 0, false)
                                }
                            }
                        }
                        None => (
                            "Disconnected".to_string(),
                            session_id.clone(),
                            false,
                            false,
                            false,
                            0,
                            false,
                        ),
                    }
                };

                let Some(scroller) = self.pinned_scroller.clone() else {
                    return div()
                        .id(SharedString::from(format!("dock-session-empty-{pane_uid}")))
                        .test_support()
                        .size_full();
                };

                let scroller_id: SharedString =
                    format!("chat-scroller-pinned-{pane_uid}-{conn_id}-{session_id}").into();
                let chat_for_entries = self.chat.clone();
                let sid_for_entries = session_id.clone();
                let sub_for_entries = subagent_id.clone();

                let status_tag = if req_action {
                    Tag::warning().outline().xsmall().child("Action")
                } else if is_running {
                    Tag::info().outline().xsmall().child("Running")
                } else if is_connected {
                    Tag::secondary().outline().xsmall().child("Idle")
                } else {
                    Tag::secondary().outline().xsmall().child("Offline")
                };

                let cancel_sub_btn =
                    (subagent_id.is_some() && can_cancel_sub && is_running).then(|| {
                        let chat = self.chat.clone();
                        let sub_sid = subagent_id.clone().unwrap_or_default();
                        Button::new(SharedString::from(format!("pinned-sub-cancel-{pane_uid}")))
                            .danger()
                            .xsmall()
                            .cursor_pointer()
                            .label("Cancel")
                            .tooltip("Cancel this subagent (session/cancel)")
                            .on_click(move |_, _, cx| {
                                chat.update(cx, |c, cx| {
                                    c.cancel_subagent_in(conn_id, sub_sid.clone(), cx);
                                });
                            })
                    });

                let mut body = div()
                    .id(SharedString::from(format!(
                        "dock-session-pinned-{pane_uid}"
                    )))
                    .test_support()
                    .p_2()
                    .flex()
                    .flex_col()
                    .size_full()
                    .min_w_0()
                    .min_h_0()
                    .overflow_hidden()
                    .child(
                        h_flex()
                            .mb_2()
                            .px_2p5()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(cx.theme().border)
                            .bg(cx.theme().secondary)
                            .flex_wrap()
                            .justify_between()
                            .items_center()
                            .gap_1p5()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1p5()
                                    .min_w_0()
                                    .child(status_tag)
                                    .child(
                                        Label::new(if subagent_id.is_some() {
                                            format!("Subagent · {agent_name}")
                                        } else {
                                            format!("{agent_name} · {title}")
                                        })
                                        .id(SharedString::from(format!(
                                            "pinned-hdr-title-{pane_uid}"
                                        )))
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground),
                                    ),
                            )
                            .when_some(cancel_sub_btn, |d, btn| {
                                d.child(div().flex_shrink_0().child(btn))
                            }),
                    );

                if items_len == 0 {
                    body = body.child(
                        div()
                            .flex()
                            .flex_grow(1.0)
                            .items_center()
                            .justify_center()
                            .p_4()
                            .child(
                                Label::new(if subagent_id.is_some() {
                                    "Waiting for subagent transcript..."
                                } else {
                                    "No messages in this session yet."
                                })
                                .id(SharedString::from(format!("pinned-empty-{pane_uid}")))
                                .text_xs()
                                .text_color(cx.theme().muted_foreground),
                            ),
                    );
                } else {
                    body = body.child(
                        div().flex_grow(1.0).min_h_0().w_full().flex().child(
                            MessageScroller::new(scroller_id, scroller, move |ix, _window, cx| {
                                chat_for_entries.update(cx, |chat, chat_cx| {
                                    render_entry_for_pane(
                                        chat,
                                        conn_id,
                                        &sid_for_entries,
                                        sub_for_entries.as_deref(),
                                        pane_uid,
                                        ix,
                                        chat_cx,
                                    )
                                })
                            })
                            .with_bottom_fade(cx.theme().background)
                            .size_full(),
                        ),
                    );
                }

                if let Some(input) = &self.pinned_input {
                    let can_send = is_connected && !is_running;
                    body = body.child(
                        div()
                            .mt_2()
                            .p_1p5()
                            .rounded_lg()
                            .border_1()
                            .border_color(cx.theme().border)
                            .bg(cx.theme().secondary)
                            .flex()
                            .items_end()
                            .gap_1p5()
                            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                                let k = event.keystroke.key.as_str();
                                let mods = &event.keystroke.modifiers;
                                if k == "enter"
                                    && !mods.shift
                                    && !mods.control
                                    && !mods.alt
                                    && !mods.platform
                                {
                                    this.submit_pinned_prompt(window, cx);
                                    cx.stop_propagation();
                                }
                            }))
                            .child(
                                div()
                                    .id(SharedString::from(format!("pinned-input-wrap-{pane_uid}")))
                                    .test_support()
                                    .flex_grow(1.0)
                                    .min_w_0()
                                    .child(Textarea::new(input).appearance(false)),
                            )
                            .child(
                                Button::new(SharedString::from(format!("pinned-send-{pane_uid}")))
                                    .primary()
                                    .xsmall()
                                    .cursor_pointer()
                                    .disabled(!can_send)
                                    .icon(Icon::new(IconName::ArrowUp))
                                    .tooltip("Send prompt to this session")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_pinned_prompt(window, cx);
                                    })),
                            ),
                    );
                }

                body
            }
        }
    }
}

// ---------------------------------------------------------------------------
// DebugLogPanel (DockPlacement::Bottom — dense live ACP JSON-RPC log)
// ---------------------------------------------------------------------------

pub(crate) struct DebugLogPanel {
    chat: Entity<ChatAI>,
    focus_handle: FocusHandle,
    tab_group: Option<WeakEntity<TabGroup>>,
    filter_input: Entity<InputState>,
    direction_filter: Option<DebugDirection>,
    expanded_seq: Option<u64>,
    /// The active connection's debug log (redraws on every incoming batch).
    followed_log: FollowedEntity,
}

impl DebugLogPanel {
    pub(crate) fn new(chat: Entity<ChatAI>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Filter kind or summary..."));
        cx.subscribe_in(
            &filter_input,
            window,
            |_this, _entity, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        )
        .detach();
        cx.observe(&chat, |this, _, cx| {
            this.follow_active_log(cx);
            cx.notify();
            if let Some(group) = &this.tab_group {
                let _ = group.update(cx, |_, cx| cx.notify());
            }
        })
        .detach();
        Self {
            chat,
            focus_handle: cx.focus_handle(),
            tab_group: None,
            filter_input,
            direction_filter: None,
            expanded_seq: None,
            followed_log: FollowedEntity::default(),
        }
    }

    fn follow_active_log(&mut self, cx: &mut Context<Self>) {
        let log = self.chat.read(cx).active_connection().debug_log.clone();
        self.followed_log
            .follow(Some(log), cx, |_, _, cx| cx.notify());
    }
}

impl EventEmitter<PanelEvent> for DebugLogPanel {}

impl Focusable for DebugLogPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for DebugLogPanel {
    fn panel_name(&self) -> &'static str {
        "debug-log"
    }

    fn closable(&self, _cx: &App) -> bool {
        false
    }

    fn zoomable(&self, _cx: &App) -> bool {
        true
    }

    fn on_added_to(
        &mut self,
        group: WeakEntity<TabGroup>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.tab_group = Some(group);
    }
}

impl Panel for DebugLogPanel {
    fn tab_name(&self, _cx: &App) -> Option<SharedString> {
        Some("ACP Log".into())
    }

    fn title(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = {
            let chat = self.chat.read(cx);
            chat.active_connection().debug_log.read(cx).len()
        };
        h_flex()
            .items_center()
            .gap_1p5()
            .child(Icon::new(IconName::SquareTerminal).xsmall())
            .child(
                Label::new(format!("ACP Debug Log ({count})"))
                    .id("dock-debug-log-title")
                    .text_xs(),
            )
    }

    fn toolbar_buttons(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Vec<Button>> {
        let chat_copy = self.chat.clone();
        let chat_clear = self.chat.clone();
        let chat_hide = self.chat.clone();
        Some(vec![
            Button::new("debug-log-copy")
                .ghost()
                .xsmall()
                .cursor_pointer()
                .label("Copy")
                .on_click(move |_, _, cx| {
                    let plain = {
                        let chat = chat_copy.read(cx);
                        chat.active_connection()
                            .debug_log
                            .read(cx)
                            .format_plain_text()
                    };
                    cx.write_to_clipboard(ClipboardItem::new_string(plain));
                }),
            Button::new("debug-log-clear")
                .ghost()
                .xsmall()
                .cursor_pointer()
                .label("Clear")
                .on_click(move |_, _, cx| {
                    let debug_log = chat_clear.read(cx).active_connection().debug_log.clone();
                    debug_log.update(cx, |log, cx| {
                        log.clear();
                        cx.notify();
                    });
                    chat_clear.update(cx, |_, cx| cx.notify());
                }),
            Button::new("debug-log-hide")
                .ghost()
                .xsmall()
                .cursor_pointer()
                .icon(Icon::new(IconName::Close))
                .tooltip("Hide ACP Debug Log dock")
                .on_click(move |_, window, cx| {
                    chat_hide.update(cx, |chat, cx| {
                        chat.toggle_debug_log_dock(window, cx);
                    });
                }),
        ])
    }

    fn zoom_control(&self, _cx: &App) -> Option<PanelControl> {
        Some(PanelControl::Toolbar)
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }
}

impl Render for DebugLogPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.follow_active_log(cx);
        let dir_filter = self.direction_filter;
        let filter = DebugLogFilter::new(dir_filter, self.filter_input.read(cx).value().as_ref());
        let expanded_seq = self.expanded_seq;

        let (total_count, filtered): (usize, Vec<_>) = {
            let chat = self.chat.read(cx);
            let log = chat.active_connection().debug_log.read(cx);
            let total = log.len();
            let matching = log
                .entries()
                .iter()
                .rev()
                .filter(|e| filter.matches(e))
                .cloned()
                .collect();
            (total, matching)
        };
        let is_filtered = filter.is_active();
        let shown_count = filtered.len();

        let dir_pill = |id: &'static str,
                        label: &'static str,
                        target: Option<DebugDirection>,
                        cx: &mut Context<Self>| {
            let active = dir_filter == target;
            let btn = Button::new(id)
                .xsmall()
                .cursor_pointer()
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.direction_filter = target;
                    cx.notify();
                }));
            if active { btn.primary() } else { btn.ghost() }
        };

        let filter_bar = h_flex()
            .px_2()
            .py_1()
            .gap_1p5()
            .items_center()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .gap_0p5()
                    .items_center()
                    .flex_shrink_0()
                    .child(dir_pill("debug-filter-all", "All", None, cx))
                    .child(dir_pill(
                        "debug-filter-in",
                        "IN",
                        Some(DebugDirection::Incoming),
                        cx,
                    ))
                    .child(dir_pill(
                        "debug-filter-out",
                        "OUT",
                        Some(DebugDirection::Outgoing),
                        cx,
                    ))
                    .child(dir_pill(
                        "debug-filter-sys",
                        "SYS",
                        Some(DebugDirection::System),
                        cx,
                    ))
                    .child(dir_pill(
                        "debug-filter-err",
                        "ERR",
                        Some(DebugDirection::Stderr),
                        cx,
                    )),
            )
            .child(
                div()
                    .id("debug-filter-input")
                    .test_support()
                    .flex_grow(1.0)
                    .max_w(px(300.))
                    .min_w(px(120.))
                    .child(Input::new(&self.filter_input).xsmall().cleanable(true)),
            )
            .when(is_filtered, |d| {
                d.child(
                    Label::new(format!("{shown_count} / {total_count}"))
                        .id("debug-filter-count")
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                )
            });

        let mut list = div()
            .py_0p5()
            .flex()
            .flex_col()
            .size_full()
            .font_family("monospace")
            .overflow_y_scrollbar();

        if filtered.is_empty() {
            let msg = if total_count == 0 {
                "No ACP protocol events recorded yet."
            } else {
                "No log entries match the current filter."
            };
            list = list.child(
                div().px_2().py_1().child(
                    Label::new(msg)
                        .id("debug-empty")
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                ),
            );
        } else {
            for (ix, entry) in filtered.into_iter().enumerate() {
                let seq = entry.seq;
                let is_expanded = expanded_seq == Some(seq);
                let ts = entry.timestamp.format("%H:%M:%S%.3f").to_string();
                let dir_color = match entry.direction {
                    DebugDirection::Incoming => cx.theme().info,
                    DebugDirection::Outgoing => cx.theme().success,
                    DebugDirection::System => cx.theme().warning,
                    DebugDirection::Stderr => cx.theme().danger,
                };
                let full_line = format!(
                    "[{}] #{} {} {}: {}",
                    ts,
                    seq,
                    entry.direction.badge(),
                    entry.kind,
                    entry.summary
                );
                let single_line_summary = entry.summary.replace('\n', " ");

                let mut row = div()
                    .id(("debug-entry", ix))
                    .test_support()
                    .px_2()
                    .py_0p5()
                    .cursor_pointer()
                    .when(ix % 2 == 1, |d| d.bg(cx.theme().secondary.opacity(0.4)))
                    .hover(|s| s.bg(cx.theme().list_hover))
                    .flex()
                    .flex_col()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.expanded_seq = if this.expanded_seq == Some(seq) {
                            None
                        } else {
                            Some(seq)
                        };
                        cx.notify();
                    }))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .child(
                                Label::new(ts)
                                    .id(("debug-ts", ix))
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .flex_shrink_0(),
                            )
                            .child(
                                div().w(px(28.)).flex_shrink_0().child(
                                    Label::new(entry.direction.badge())
                                        .id(("debug-dir", ix))
                                        .text_xs()
                                        .text_color(dir_color),
                                ),
                            )
                            .child(
                                Label::new(entry.kind)
                                    .id(("debug-kind", ix))
                                    .text_xs()
                                    .flex_shrink_0(),
                            )
                            .child(
                                div()
                                    .flex_grow(1.0)
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(
                                        Label::new(single_line_summary)
                                            .id(("debug-summary", ix))
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground),
                                    ),
                            ),
                    );

                if is_expanded {
                    let copy_payload = full_line;
                    row = row.child(
                        h_flex()
                            .mt_1()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .bg(cx.theme().muted)
                            .justify_between()
                            .items_start()
                            .gap_2()
                            .child(
                                Label::new(entry.summary)
                                    .id(("debug-expanded-body", ix))
                                    .text_xs(),
                            )
                            .child(
                                Button::new(SharedString::from(format!("debug-copy-row-{ix}")))
                                    .ghost()
                                    .xsmall()
                                    .cursor_pointer()
                                    .label("Copy")
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy_payload.clone(),
                                        ));
                                    }),
                            ),
                    );
                }

                list = list.child(row);
            }
        }

        div()
            .id("dock-debug-log-panel")
            .test_support()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .child(filter_bar)
            .child(div().flex_grow(1.0).min_h_0().w_full().child(list))
    }
}

// ---------------------------------------------------------------------------
// FileViewerPanel (DockPlacement::Right — docked read-only syntax-highlighted Editor)
// ---------------------------------------------------------------------------

enum FileViewerPanelState {
    Loading,
    Loaded {
        editor_state: Entity<EditorState>,
        truncated: bool,
    },
    Error(String),
}

pub(crate) struct FileViewerPanel {
    chat: Entity<ChatAI>,
    path: PathBuf,
    full_path_str: String,
    title: String,
    state: FileViewerPanelState,
    focus_handle: FocusHandle,
}

impl FileViewerPanel {
    pub(crate) fn new(
        chat: Entity<ChatAI>,
        path: PathBuf,
        title_override: Option<String>,
        line: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let display_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| path.display().to_string());
        let title = match title_override {
            Some(custom) => custom,
            None => match line {
                Some(l) => format!("{display_name}:{l}"),
                None => display_name,
            },
        };
        let full_path_str = path.display().to_string();
        let lang = language_for_path(&path);
        let load_path = path.clone();
        let bg = cx.background_executor().clone();

        cx.spawn_in(window, async move |this, cx| {
            let load_result = bg.spawn(async move { load_file_preview(&load_path) }).await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.state = match load_result {
                    Ok((text, truncated)) => {
                        let is_markdown = lang == "markdown";
                        let editor_state = cx.new(|cx| {
                            let mut state = EditorState::new(window, cx)
                                .language(lang)
                                .line_number(true)
                                .soft_wrap(is_markdown);
                            state.set_value(&text, window, cx);
                            if let Some(target_line) = line {
                                let row = target_line.saturating_sub(1);
                                state.set_cursor_position(Position::new(row, 0), window, cx);
                            }
                            state
                        });
                        FileViewerPanelState::Loaded {
                            editor_state,
                            truncated,
                        }
                    }
                    Err(err) => FileViewerPanelState::Error(err),
                };
                cx.notify();
            });
        })
        .detach();

        Self {
            chat,
            path,
            full_path_str,
            title,
            state: FileViewerPanelState::Loading,
            focus_handle: cx.focus_handle(),
        }
    }
}

impl EventEmitter<PanelEvent> for FileViewerPanel {}

impl Focusable for FileViewerPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for FileViewerPanel {
    fn panel_name(&self) -> &'static str {
        "file-viewer"
    }

    fn closable(&self, _cx: &App) -> bool {
        true
    }

    fn zoomable(&self, _cx: &App) -> bool {
        true
    }

    fn on_removed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.path.clone();
        self.chat.update(cx, |chat, cx| {
            chat.on_file_panel_removed(&path, window, cx);
        });
    }
}

impl Panel for FileViewerPanel {
    fn tab_name(&self, _cx: &App) -> Option<SharedString> {
        Some(self.title.clone().into())
    }

    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .items_center()
            .gap_1()
            .child(Icon::new(IconName::FileText).xsmall())
            .child(
                Label::new(self.title.clone())
                    .id(SharedString::from(format!(
                        "file-viewer-tab-{}",
                        self.full_path_str
                    )))
                    .text_xs(),
            )
    }

    fn toolbar_buttons(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Vec<Button>> {
        let path_for_copy = self.full_path_str.clone();
        Some(vec![
            Button::new("file-viewer-copy-path")
                .ghost()
                .xsmall()
                .cursor_pointer()
                .label("Copy path")
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(path_for_copy.clone()));
                }),
        ])
    }

    fn zoom_control(&self, _cx: &App) -> Option<PanelControl> {
        Some(PanelControl::Toolbar)
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }
}

impl Render for FileViewerPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut content = div()
            .id("dock-file-viewer-panel")
            .test_support()
            .p_2()
            .flex()
            .flex_col()
            .gap_2()
            .size_full();

        content = content.child(
            Label::new(self.full_path_str.clone())
                .id("file-viewer-path")
                .text_xs()
                .text_color(cx.theme().muted_foreground),
        );

        match &self.state {
            FileViewerPanelState::Loading => {
                content = content.child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .py_4()
                        .child(Spinner::new().small())
                        .child(
                            Label::new("Loading file preview...")
                                .id("file-viewer-loading")
                                .text_xs()
                                .text_color(cx.theme().muted_foreground),
                        ),
                );
            }
            FileViewerPanelState::Error(err) => {
                content = content.child(Alert::error("file-viewer-err", err.clone()));
            }
            FileViewerPanelState::Loaded {
                editor_state,
                truncated,
            } => {
                if *truncated {
                    content = content.child(
                        Label::new("Preview truncated to 512 KB.")
                            .id("file-viewer-truncated")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    );
                }
                content = content.child(
                    div()
                        .flex_grow(1.0)
                        .min_h_0()
                        .w_full()
                        .child(Editor::new(editor_state).readonly(true).h_full()),
                );
            }
        }

        content
    }
}
