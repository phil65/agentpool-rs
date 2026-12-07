//! Agent profile selector bar, "Manage ACP Agents" sheet, and official ACP Registry browser.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use gpui_kit::{
    AppContext as _, ClipboardItem, Context, Div, Entity, InteractiveElement as _, IntoElement,
    ObjectFit, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, StyledImage as _, TestSupportExt as _, Window,
    component::{
        ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _,
        alert::Alert,
        button::*,
        h_flex,
        input::{Input, InputEvent, InputState, Textarea, TextareaState},
        label::Label,
        scroll::ScrollableElement as _,
        select::Select,
        separator::Separator,
        spinner::Spinner,
        switch::Switch,
        tag::Tag,
        tooltip::Tooltip,
    },
    div, img,
    prelude::FluentBuilder as _,
    px,
};

use crate::{
    chat::ChatAI,
    services::agent::{
        AgentProfile, AgentSource, PackageRunner, RegistryAgent, auto_approve_args,
        cached_binary_size_bytes, clear_cached_binaries, current_platform_key, default_cache_dir,
        ensure_cached_icons, fetch_registry, format_args_line, format_bytes, format_env_lines,
        format_header_lines, is_binary_cached, is_command_available, is_remote_acp_url,
        parse_args_line, parse_env_lines, parse_header_lines,
    },
};

/// "Needs Node.js (npx)"-style warning for a registry agent whose package runner is not on
/// `PATH`, with the full explanation (what to install, where) as tooltip.
fn missing_runner_tag(
    id: impl Into<gpui_kit::ElementId>,
    agent_name: &str,
    runner: PackageRunner,
) -> impl IntoElement {
    let explanation = runner.missing_message(agent_name);
    div()
        .id(id)
        .test_support()
        .tooltip(move |window, cx| Tooltip::new(explanation.clone()).build(window, cx))
        .child(Tag::warning().outline().xsmall().child(format!(
            "Needs {} ({})",
            runner.toolchain(),
            runner.program()
        )))
}

/// Render the connect bar shown when disconnected: saved profile picker + ad-hoc command fallback.
pub(crate) fn render_connect_bar(chat: &ChatAI, cx: &mut Context<ChatAI>) -> Div {
    let conn = chat.active_connection();
    let is_connecting = conn.is_connecting();
    let reconnect_label = conn.last_connect_target.as_ref().map(|t| t.display_label());
    let has_profiles = !chat.agent_profiles.profiles().is_empty();

    let mut bar = div().p_2().flex().flex_col().gap_2();

    if let Some(target_label) = reconnect_label
        && !is_connecting
    {
        bar = bar.child(
            h_flex()
                .px_2()
                .py_1p5()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().secondary)
                .justify_between()
                .items_center()
                .gap_2()
                .child(
                    Label::new(format!("Disconnected from {target_label}"))
                        .id("reconnect-banner-label")
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                )
                .child(
                    Button::new("reconnect-agent")
                        .primary()
                        .xsmall()
                        .cursor_pointer()
                        .icon(Icon::new(IconName::RefreshCw))
                        .label("Reconnect")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.reconnect_agent(cx);
                        })),
                ),
        );
    }

    if has_profiles {
        bar = bar.child(
            h_flex()
                .items_center()
                .gap_2()
                .child(
                    Label::new("Agent")
                        .id("connect-profile-label")
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                )
                .child(
                    div()
                        .flex_grow(1.0)
                        .child(Select::new(&chat.profile_select)),
                )
                .child(
                    Button::new("connect-profile")
                        .primary()
                        .small()
                        .cursor_pointer()
                        .loading(is_connecting)
                        .disabled(chat.selected_profile_id.is_none())
                        .label(if is_connecting {
                            "Connecting"
                        } else {
                            "Connect"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.connect_selected_profile(cx);
                        })),
                )
                .child(
                    Button::new("connect-manage-agents")
                        .outline()
                        .small()
                        .cursor_pointer()
                        .icon(Icon::new(IconName::Settings2))
                        .label("Manage")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_agents_manager_sheet(window, cx);
                        })),
                ),
        );
    }

    let quick_btn = Button::new("connect-agent")
        .small()
        .cursor_pointer()
        .map(|b| {
            if has_profiles {
                b.outline()
            } else {
                b.primary()
            }
        })
        .loading(is_connecting && !has_profiles)
        .label(if has_profiles {
            "Run cmd"
        } else if is_connecting {
            "Connecting"
        } else {
            "Connect"
        })
        .on_click(cx.listener(ChatAI::on_connect_click));

    let quick_row = h_flex()
        .items_center()
        .gap_2()
        .child(div().flex_grow(1.0).child(Input::new(&chat.command_input)))
        .child(quick_btn)
        .when(!has_profiles, |d| {
            d.child(
                Button::new("connect-manage-agents")
                    .outline()
                    .small()
                    .cursor_pointer()
                    .icon(Icon::new(IconName::Settings2))
                    .label("Manage")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_agents_manager_sheet(window, cx);
                    })),
            )
        });

    bar.child(quick_row)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgentsTab {
    Saved,
    Registry,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct BinaryCacheStatus {
    is_cached: bool,
    size_bytes: u64,
}

fn compute_binary_cache_statuses(
    cache_dir: &Path,
    agents: &[RegistryAgent],
    platform: &str,
) -> HashMap<String, BinaryCacheStatus> {
    let mut statuses = HashMap::with_capacity(agents.len());
    for agent in agents {
        let is_cached = is_binary_cached(cache_dir, agent, platform);
        let size_bytes = if is_cached {
            cached_binary_size_bytes(cache_dir, &agent.id)
        } else {
            0
        };
        statuses.insert(
            agent.id.clone(),
            BinaryCacheStatus {
                is_cached,
                size_bytes,
            },
        );
    }
    statuses
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgentFormMode {
    Local,
    Remote,
}

/// Interactive view mounted inside the "Manage ACP Agents" slide-over sheet.
pub(crate) struct AgentsManagerView {
    chat: Entity<ChatAI>,
    active_tab: AgentsTab,
    form_mode: AgentFormMode,
    editing_id: Option<String>,
    editing_registry_id: Option<String>,
    /// Auto-approve switch of the registry profile being edited.
    editing_auto_approve: bool,
    /// "Local tools" switch of the profile being edited ([`AgentProfile::local_tools`]).
    editing_local_tools: bool,
    /// [`AgentProfile::local_tools_trust_agent`] of the profile being edited.
    editing_local_tools_trust_agent: bool,
    name_input: Entity<InputState>,
    command_input: Entity<InputState>,
    args_input: Entity<InputState>,
    env_input: Entity<TextareaState>,
    url_input: Entity<InputState>,
    bearer_token_input: Entity<InputState>,
    headers_input: Entity<TextareaState>,
    form_error: Option<String>,
    registry_search_input: Entity<InputState>,
    registry_loading: bool,
    registry_error: Option<String>,
    /// Cached `(is_cached, size_bytes)` per registry agent ID, populated off-thread so
    /// `render_registry_tab` performs zero filesystem I/O.
    binary_cache_status: HashMap<String, BinaryCacheStatus>,
    binary_cache_generation: u64,
    /// Cached `PATH` availability for custom profile commands and registry runtimes (`npx`, `uvx`),
    /// populated off-thread so `render` performs zero filesystem I/O.
    command_availability: HashMap<String, bool>,
    command_availability_generation: u64,
}

impl AgentsManagerView {
    fn new(
        chat: Entity<ChatAI>,
        initial_commands: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. Claude Code (ACP)"));
        let command_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. claude-agent-acp or uvx"));
        let args_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Optional args, e.g. agentpool serve-acp")
        });
        let env_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 5)
                .soft_wrap(false)
                .placeholder("Optional KEY=VALUE (one per line)")
        });
        let url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("e.g. ws://localhost:8765/acp or https://host/acp")
        });
        let bearer_token_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Optional Bearer token (Authorization: Bearer ...)")
        });
        let headers_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 4)
                .soft_wrap(false)
                .placeholder("Optional Header-Name: value (one per line)")
        });
        let registry_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Search ACP Registry by name, description, or license...")
        });

        cx.subscribe_in(
            &registry_search_input,
            window,
            |_this, _entity, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        )
        .detach();

        let mut view = Self {
            chat,
            active_tab: AgentsTab::Saved,
            form_mode: AgentFormMode::Local,
            editing_id: None,
            editing_registry_id: None,
            editing_auto_approve: false,
            editing_local_tools: false,
            editing_local_tools_trust_agent: false,
            name_input,
            command_input,
            args_input,
            env_input,
            url_input,
            bearer_token_input,
            headers_input,
            form_error: None,
            registry_search_input,
            registry_loading: false,
            registry_error: None,
            binary_cache_status: HashMap::new(),
            binary_cache_generation: 0,
            command_availability: HashMap::new(),
            command_availability_generation: 0,
        };
        view.refresh_command_availability_for(initial_commands, cx);
        view
    }

    fn refresh_command_availability(&mut self, cx: &mut Context<Self>) {
        let commands: Vec<String> = self
            .chat
            .read(cx)
            .agent_profiles
            .profiles()
            .iter()
            .filter_map(|p| match &p.source {
                AgentSource::Custom { command, .. } => {
                    let s = command.to_string_lossy().into_owned();
                    (!s.is_empty()).then_some(s)
                }
                AgentSource::Registry { .. } | AgentSource::Remote { .. } => None,
            })
            .collect();
        self.refresh_command_availability_for(commands, cx);
    }

    fn refresh_command_availability_for(
        &mut self,
        extra_commands: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let mut commands: HashSet<String> = extra_commands.into_iter().collect();
        // Also probe common ACP Registry package runners for Registry tab warnings.
        commands.insert("npx".to_string());
        commands.insert("uvx".to_string());

        self.command_availability_generation = self.command_availability_generation.wrapping_add(1);
        let generation = self.command_availability_generation;
        let commands: Vec<String> = commands.into_iter().collect();
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let results = bg
                .spawn(async move {
                    let mut map = HashMap::with_capacity(commands.len());
                    for cmd in commands {
                        let available = is_command_available(Path::new(&cmd));
                        map.insert(cmd, available);
                    }
                    map
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.command_availability_generation == generation {
                    view.command_availability = results;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn refresh_binary_cache_status(&mut self, cx: &mut Context<Self>) {
        let agents = self
            .chat
            .read(cx)
            .registry_cache
            .as_ref()
            .map(|idx| idx.agents.clone())
            .unwrap_or_default();
        self.binary_cache_generation = self.binary_cache_generation.wrapping_add(1);
        let generation = self.binary_cache_generation;
        if agents.is_empty() {
            self.binary_cache_status.clear();
            return;
        }
        let cache_dir = default_cache_dir();
        let platform = current_platform_key();
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let statuses = bg
                .spawn(async move { compute_binary_cache_statuses(&cache_dir, &agents, &platform) })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.binary_cache_generation == generation {
                    view.binary_cache_status = statuses;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn switch_tab(&mut self, tab: AgentsTab, cx: &mut Context<Self>) {
        self.active_tab = tab;
        self.refresh_command_availability(cx);
        if tab == AgentsTab::Registry {
            if self.chat.read(cx).registry_cache.is_none() && !self.registry_loading {
                self.load_registry(false, cx);
            } else {
                self.refresh_binary_cache_status(cx);
            }
        }
        cx.notify();
    }

    fn load_registry(&mut self, force_refresh: bool, cx: &mut Context<Self>) {
        if self.registry_loading {
            return;
        }
        self.registry_loading = true;
        self.registry_error = None;
        cx.notify();

        let chat = self.chat.clone();
        cx.spawn(async move |this, cx| {
            let cache_dir = default_cache_dir();
            let cache_dir_icons = cache_dir.clone();
            let result = smol::unblock(move || fetch_registry(&cache_dir, force_refresh)).await;
            let loaded_agents = result.as_ref().ok().map(|idx| idx.agents.clone());
            let _ = this.update(cx, |view, cx| {
                view.registry_loading = false;
                match result {
                    Ok(index) => {
                        chat.update(cx, |c, cx| {
                            c.registry_cache = Some(index);
                            cx.notify();
                        });
                        view.registry_error = None;
                        view.refresh_binary_cache_status(cx);
                    }
                    Err(err) => {
                        view.registry_error = Some(format!("{err}"));
                    }
                }
                cx.notify();
            });
            if let Some(agents) = loaded_agents {
                let icons =
                    smol::unblock(move || ensure_cached_icons(&cache_dir_icons, &agents)).await;
                if !icons.is_empty() {
                    let _ = this.update(cx, |_view, cx| {
                        chat.update(cx, |c, cx| {
                            c.registry_icons.extend(icons);
                            cx.notify();
                        });
                    });
                }
            }
        })
        .detach();
    }

    fn load_for_edit(
        &mut self,
        profile: &AgentProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_tab = AgentsTab::Saved;
        self.editing_id = Some(profile.id.clone());
        self.editing_local_tools = profile.local_tools;
        self.editing_local_tools_trust_agent = profile.local_tools_trust_agent;
        self.form_error = None;
        self.name_input.update(cx, |s, cx| {
            s.set_value(&profile.name, window, cx);
        });
        match &profile.source {
            AgentSource::Custom { command, args, env } => {
                self.form_mode = AgentFormMode::Local;
                self.editing_registry_id = None;
                let cmd_str = command.display().to_string();
                let args_str = format_args_line(args);
                let env_str = format_env_lines(env);
                self.command_input
                    .update(cx, |s, cx| s.set_value(&cmd_str, window, cx));
                self.args_input
                    .update(cx, |s, cx| s.set_value(&args_str, window, cx));
                self.env_input
                    .update(cx, |s, cx| s.set_value(&env_str, window, cx));
                self.url_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.bearer_token_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.headers_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
            }
            AgentSource::Registry {
                registry_id,
                env,
                auto_approve,
            } => {
                self.form_mode = AgentFormMode::Local;
                self.editing_registry_id = Some(registry_id.clone());
                self.editing_auto_approve = *auto_approve;
                let env_str = format_env_lines(env);
                self.command_input
                    .update(cx, |s, cx| s.set_value(registry_id, window, cx));
                self.args_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.env_input
                    .update(cx, |s, cx| s.set_value(&env_str, window, cx));
                self.url_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.bearer_token_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.headers_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
            }
            AgentSource::Remote {
                url,
                bearer_token,
                headers,
            } => {
                self.form_mode = AgentFormMode::Remote;
                self.editing_registry_id = None;
                let token_str = bearer_token.as_deref().unwrap_or("");
                let headers_str = format_header_lines(headers);
                self.url_input
                    .update(cx, |s, cx| s.set_value(url, window, cx));
                self.bearer_token_input
                    .update(cx, |s, cx| s.set_value(token_str, window, cx));
                self.headers_input
                    .update(cx, |s, cx| s.set_value(&headers_str, window, cx));
                self.command_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.args_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.env_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
            }
        }
        cx.notify();
    }

    fn reset_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.form_mode = AgentFormMode::Local;
        self.editing_id = None;
        self.editing_registry_id = None;
        self.editing_auto_approve = false;
        self.editing_local_tools = false;
        self.editing_local_tools_trust_agent = false;
        self.form_error = None;
        self.name_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.command_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.args_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.env_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.url_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.bearer_token_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.headers_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    fn save_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.name_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            self.form_error = Some("Please enter a display name for the agent.".to_string());
            cx.notify();
            return;
        }

        let editing_registry_id = self.editing_registry_id.clone();
        let local_tools = self.editing_local_tools;
        let trust_agent = local_tools && self.editing_local_tools_trust_agent;
        let save_result = if let Some(registry_id) = editing_registry_id {
            let env_raw = self.env_input.read(cx).text().to_string();
            let env = match parse_env_lines(&env_raw) {
                Ok(map) => map,
                Err(err) => {
                    self.form_error = Some(err);
                    cx.notify();
                    return;
                }
            };
            let auto_approve = self.editing_auto_approve;
            self.chat.update(cx, |chat, cx| {
                let id = self
                    .editing_id
                    .clone()
                    .unwrap_or_else(|| chat.agent_profiles.unique_id_for_name(&name));
                let mut profile = AgentProfile::registry(id, name, registry_id, env);
                profile.set_auto_approve(auto_approve);
                profile.local_tools = local_tools;
                profile.local_tools_trust_agent = trust_agent;
                chat.upsert_agent_profile(profile, window, cx)
            })
        } else if self.form_mode == AgentFormMode::Remote {
            let url_raw = self.url_input.read(cx).value().trim().to_string();
            if !is_remote_acp_url(&url_raw) {
                self.form_error = Some(
                    "Please enter a valid ws://, wss://, http://, or https:// endpoint URL."
                        .to_string(),
                );
                cx.notify();
                return;
            }
            let bearer_raw = self.bearer_token_input.read(cx).value().trim().to_string();
            let headers_raw = self.headers_input.read(cx).text().to_string();
            let headers = match parse_header_lines(&headers_raw) {
                Ok(map) => map,
                Err(err) => {
                    self.form_error = Some(err);
                    cx.notify();
                    return;
                }
            };
            self.chat.update(cx, |chat, cx| {
                let id = self
                    .editing_id
                    .clone()
                    .unwrap_or_else(|| chat.agent_profiles.unique_id_for_name(&name));
                let mut profile =
                    AgentProfile::remote(id, name, url_raw, Some(bearer_raw), headers);
                profile.local_tools = local_tools;
                profile.local_tools_trust_agent = trust_agent;
                chat.upsert_agent_profile(profile, window, cx)
            })
        } else {
            let command_raw = self.command_input.read(cx).value().trim().to_string();
            let args_raw = self.args_input.read(cx).value().to_string();
            let env_raw = self.env_input.read(cx).text().to_string();
            if command_raw.is_empty() {
                self.form_error = Some("Please enter an executable or command.".to_string());
                cx.notify();
                return;
            }
            let env = match parse_env_lines(&env_raw) {
                Ok(map) => map,
                Err(err) => {
                    self.form_error = Some(err);
                    cx.notify();
                    return;
                }
            };
            let args = parse_args_line(&args_raw);
            self.chat.update(cx, |chat, cx| {
                let id = self
                    .editing_id
                    .clone()
                    .unwrap_or_else(|| chat.agent_profiles.unique_id_for_name(&name));
                let mut profile =
                    AgentProfile::custom(id, name, PathBuf::from(command_raw), args, env);
                profile.local_tools = local_tools;
                profile.local_tools_trust_agent = trust_agent;
                chat.upsert_agent_profile(profile, window, cx)
            })
        };

        match save_result {
            Ok(()) => {
                self.reset_form(window, cx);
                self.refresh_command_availability(cx);
            }
            Err(err) => {
                self.form_error = Some(format!("Failed to save config: {err}"));
                cx.notify();
            }
        }
    }

    fn render_saved_tab(&mut self, cx: &mut Context<Self>) -> Div {
        let (profiles, default_id, registry_agents) = {
            let chat = self.chat.read(cx);
            // Registry id -> (agent name, runner it needs here), from the cached index.
            let platform = current_platform_key();
            let registry_agents: HashMap<String, (String, Option<PackageRunner>)> = chat
                .registry_cache
                .as_ref()
                .map(|index| {
                    index
                        .agents
                        .iter()
                        .map(|a| (a.id.clone(), (a.name.clone(), a.package_runner(&platform))))
                        .collect()
                })
                .unwrap_or_default();
            (
                chat.agent_profiles.profiles().to_vec(),
                chat.agent_profiles.default_agent_id().map(str::to_string),
                registry_agents,
            )
        };

        let mut list = div()
            .flex()
            .flex_col()
            .gap_1p5()
            .max_h(px(210.))
            .overflow_y_scrollbar();

        if profiles.is_empty() {
            list = list.child(
                Label::new(
                    "No saved ACP agents yet. Add a custom agent below or install one from the ACP Registry tab.",
                )
                .id("agents-empty")
                .text_xs()
                .text_color(cx.theme().muted_foreground),
            );
        } else {
            for (ix, profile) in profiles.into_iter().enumerate() {
                let is_default = default_id.as_deref() == Some(profile.id.as_str());
                let is_editing = self.editing_id.as_deref() == Some(profile.id.as_str());
                let is_registry = matches!(profile.source, AgentSource::Registry { .. });
                let auto_approve = profile.auto_approve();
                let local_tools = profile.local_tools;
                let local_tools_trusted = profile.local_tools && profile.local_tools_trust_agent;
                let missing_runner = match &profile.source {
                    AgentSource::Registry { registry_id, .. } => registry_agents
                        .get(registry_id)
                        .and_then(|(name, runner)| runner.map(|r| (name.clone(), r)))
                        .filter(|(_, runner)| {
                            self.command_availability.get(runner.program()) == Some(&false)
                        }),
                    _ => None,
                };
                let remote_badge = match &profile.source {
                    AgentSource::Remote {
                        url, bearer_token, ..
                    } => {
                        let lower = url.to_ascii_lowercase();
                        let kind = if lower.starts_with("ws://") || lower.starts_with("wss://") {
                            "Remote WS"
                        } else {
                            "Remote HTTP"
                        };
                        Some((kind, bearer_token.is_some()))
                    }
                    _ => None,
                };
                let command_available = match &profile.source {
                    AgentSource::Custom { command, .. } => self
                        .command_availability
                        .get(&command.to_string_lossy().into_owned())
                        .copied(),
                    AgentSource::Registry { .. } | AgentSource::Remote { .. } => None,
                };
                let defaults_count = profile.default_config_options.len();
                let profile_for_edit = profile.clone();
                let id_for_connect = profile.id.clone();
                let id_for_default = profile.id.clone();
                let id_for_delete = profile.id.clone();

                list = list.child(
                    div()
                        .id(("agent-profile-row", ix))
                        .p_2()
                        .rounded_md()
                        .border_1()
                        .border_color(if is_editing {
                            cx.theme().accent
                        } else {
                            cx.theme().border
                        })
                        .bg(cx.theme().secondary)
                        .flex()
                        .items_center()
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
                                            Label::new(profile.name.clone())
                                                .id(("agent-profile-name", ix))
                                                .text_sm(),
                                        )
                                        .when(is_default, |d| {
                                            d.child(Tag::secondary().xsmall().child("Default"))
                                        })
                                        .when(is_registry, |d| {
                                            d.child(
                                                Tag::info().outline().xsmall().child("Registry"),
                                            )
                                        })
                                        .when(auto_approve, |d| {
                                            d.child(
                                                Tag::warning()
                                                    .outline()
                                                    .xsmall()
                                                    .child("Auto-approve"),
                                            )
                                        })
                                        .when(local_tools, |d| {
                                            d.child(Tag::warning().outline().xsmall().child(
                                                if local_tools_trusted {
                                                    "Local tools (agent approves)"
                                                } else {
                                                    "Local tools"
                                                },
                                            ))
                                        })
                                        .when_some(remote_badge, |d, (kind, has_token)| {
                                            d.child(
                                                div()
                                                    .id(("agent-profile-remote", ix))
                                                    .test_support()
                                                    .child(
                                                        Tag::info().outline().xsmall().child(kind),
                                                    ),
                                            )
                                            .when(
                                                has_token,
                                                |d| {
                                                    d.child(
                                                        Tag::secondary()
                                                            .outline()
                                                            .xsmall()
                                                            .child("Bearer"),
                                                    )
                                                },
                                            )
                                        })
                                        .when(command_available == Some(true), |d| {
                                            d.child(
                                                div()
                                                    .id(("agent-profile-ready", ix))
                                                    .test_support()
                                                    .child(
                                                        Tag::success()
                                                            .outline()
                                                            .xsmall()
                                                            .child("Ready"),
                                                    ),
                                            )
                                        })
                                        .when_some(missing_runner, |d, (name, runner)| {
                                            d.child(missing_runner_tag(
                                                ("agent-profile-missing-runner", ix),
                                                &name,
                                                runner,
                                            ))
                                        })
                                        .when(command_available == Some(false), |d| {
                                            d.child(
                                                div()
                                                    .id(("agent-profile-missing", ix))
                                                    .test_support()
                                                    .child(
                                                        Tag::warning()
                                                            .outline()
                                                            .xsmall()
                                                            .child("Not on PATH"),
                                                    ),
                                            )
                                        })
                                        .when(defaults_count > 0, |d| {
                                            d.child(
                                                Tag::secondary()
                                                    .outline()
                                                    .xsmall()
                                                    .child(format!("{defaults_count} default(s)")),
                                            )
                                        }),
                                )
                                .child(
                                    Label::new(profile.display_command())
                                        .id(("agent-profile-cmd", ix))
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "agent-profile-connect-{ix}"
                                    )))
                                    .primary()
                                    .xsmall()
                                    .cursor_pointer()
                                    .label("Connect")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.chat.update(cx, |chat, cx| {
                                            chat.connect_profile_by_id(&id_for_connect, cx);
                                        });
                                        window.close_sheet(cx);
                                    })),
                                )
                                .when(!is_default, |d| {
                                    d.child(
                                        Button::new(SharedString::from(format!(
                                            "agent-profile-default-{ix}"
                                        )))
                                        .outline()
                                        .xsmall()
                                        .cursor_pointer()
                                        .label("Default")
                                        .on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                let res = this.chat.update(cx, |chat, cx| {
                                                    chat.set_default_agent_profile(
                                                        id_for_default.clone(),
                                                        window,
                                                        cx,
                                                    )
                                                });
                                                if let Err(err) = res {
                                                    this.form_error = Some(format!(
                                                        "Failed to save default: {err}"
                                                    ));
                                                }
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                })
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "agent-profile-edit-{ix}"
                                    )))
                                    .outline()
                                    .xsmall()
                                    .cursor_pointer()
                                    .label("Edit")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.load_for_edit(&profile_for_edit, window, cx);
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "agent-profile-delete-{ix}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .cursor_pointer()
                                    .icon(Icon::new(IconName::Delete))
                                    .tooltip("Delete agent profile")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if this.editing_id.as_deref()
                                            == Some(id_for_delete.as_str())
                                        {
                                            this.reset_form(window, cx);
                                        }
                                        let res = this.chat.update(cx, |chat, cx| {
                                            chat.delete_agent_profile(&id_for_delete, window, cx)
                                        });
                                        if let Err(err) = res {
                                            this.form_error =
                                                Some(format!("Failed to delete profile: {err}"));
                                        } else {
                                            this.refresh_command_availability(cx);
                                        }
                                        cx.notify();
                                    })),
                                ),
                        ),
                );
            }
        }

        let is_editing = self.editing_id.is_some();
        let editing_registry_id = self.editing_registry_id.clone();
        let is_remote_mode =
            editing_registry_id.is_none() && self.form_mode == AgentFormMode::Remote;

        let form = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        Label::new(if editing_registry_id.is_some() {
                            "Edit Registry Agent Profile"
                        } else if is_editing {
                            "Edit Agent Profile"
                        } else if is_remote_mode {
                            "Add Remote ACP Server"
                        } else {
                            "Add Custom ACP Agent"
                        })
                        .id("agent-form-heading")
                        .text_sm(),
                    )
                    .when(editing_registry_id.is_none(), |d| {
                        let local_btn = Button::new("agent-form-mode-local")
                            .xsmall()
                            .cursor_pointer()
                            .label("Local Command")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.form_mode = AgentFormMode::Local;
                                this.form_error = None;
                                cx.notify();
                            }));
                        let local_btn = if !is_remote_mode {
                            local_btn.primary()
                        } else {
                            local_btn.outline()
                        };
                        let remote_btn = Button::new("agent-form-mode-remote")
                            .xsmall()
                            .cursor_pointer()
                            .label("Remote URL")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.form_mode = AgentFormMode::Remote;
                                this.form_error = None;
                                cx.notify();
                            }));
                        let remote_btn = if is_remote_mode {
                            remote_btn.primary()
                        } else {
                            remote_btn.outline()
                        };
                        d.child(h_flex().gap_1().child(local_btn).child(remote_btn))
                    }),
            )
            .when_some(editing_registry_id.clone(), |d, rid| {
                d.child(
                    h_flex()
                        .items_center()
                        .gap_1p5()
                        .child(
                            Label::new("Registry ID:")
                                .id("agent-form-reg-label")
                                .text_xs()
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(Tag::secondary().xsmall().child(rid.clone())),
                )
                .when_some(auto_approve_args(&rid), |d, args| {
                    let flag = args.join(" ");
                    d.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                Switch::new("agent-form-auto-approve")
                                    .small()
                                    .checked(self.editing_auto_approve)
                                    .label("Auto-approve tool calls")
                                    .on_change(cx.listener(|this, checked, _, cx| {
                                        this.editing_auto_approve = *checked;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Label::new(format!(
                                    "Starts the agent with `{flag}`: it runs tools without asking \
                                     for permission. Also applies when another agent delegates \
                                     to it via `ask_agent`."
                                ))
                                .id("agent-form-auto-approve-hint")
                                .text_xs()
                                .text_color(cx.theme().muted_foreground),
                            ),
                    )
                })
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        Switch::new("agent-form-local-tools")
                            .small()
                            .checked(self.editing_local_tools)
                            .label("Local tools")
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.editing_local_tools = *checked;
                                cx.notify();
                            })),
                    )
                    .child(
                        Label::new(
                            "Offers the agent files and a shell on this machine (the \
                             `agentpool-local` MCP server): reading runs freely, writing files \
                             and running commands ask you first. Only the session's working \
                             directory and additional directories are reachable. For remote \
                             agents; a local agent has its own tools.",
                        )
                        .id("agent-form-local-tools-hint")
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                    )
                    .when(self.editing_local_tools, |d| {
                        d.child(
                            Switch::new("agent-form-local-tools-trust-agent")
                                .small()
                                .checked(self.editing_local_tools_trust_agent)
                                .label("Leave approvals to the agent")
                                .on_change(cx.listener(|this, checked, _, cx| {
                                    this.editing_local_tools_trust_agent = *checked;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Label::new(
                                "Writes and commands no longer ask here; only the agent's own \
                                 permission requests do (if it sends any). For agents you trust. \
                                 The directory limits still apply.",
                            )
                            .id("agent-form-local-tools-trust-agent-hint")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        Label::new("Name")
                            .id("agent-form-name-label")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        div()
                            .id("agent-form-name-input")
                            .test_support()
                            .child(Input::new(&self.name_input)),
                    ),
            )
            .when(is_remote_mode, |d| {
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            Label::new("Endpoint URL (ws://, wss://, http://, https://)")
                                .id("agent-form-url-label")
                                .text_xs()
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(
                            div()
                                .id("agent-form-url-input")
                                .test_support()
                                .child(Input::new(&self.url_input)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            Label::new("Bearer Token (optional)")
                                .id("agent-form-token-label")
                                .text_xs()
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(
                            div()
                                .id("agent-form-token-input")
                                .test_support()
                                .child(Input::new(&self.bearer_token_input)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            Label::new("Custom Headers (Header-Name: value per line)")
                                .id("agent-form-headers-label")
                                .text_xs()
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(Textarea::new(&self.headers_input)),
                )
            })
            .when(editing_registry_id.is_none() && !is_remote_mode, |d| {
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            Label::new("Command")
                                .id("agent-form-cmd-label")
                                .text_xs()
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(Input::new(&self.command_input)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            Label::new("Arguments")
                                .id("agent-form-args-label")
                                .text_xs()
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(Input::new(&self.args_input)),
                )
            })
            .when(!is_remote_mode, |d| {
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            Label::new("Environment (KEY=VALUE per line)")
                                .id("agent-form-env-label")
                                .text_xs()
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(Textarea::new(&self.env_input)),
                )
            })
            .when_some(self.form_error.clone(), |d, err| {
                d.child(Alert::error("agent-form-error", err))
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .when(is_editing, |d| {
                        d.child(
                            Button::new("agent-form-reset")
                                .outline()
                                .small()
                                .cursor_pointer()
                                .label("Cancel edit")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.reset_form(window, cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("agent-form-save")
                            .primary()
                            .small()
                            .cursor_pointer()
                            .label(if is_editing {
                                "Update Agent"
                            } else {
                                "Save Agent"
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save_form(window, cx);
                            })),
                    ),
            );

        div()
            .flex()
            .flex_col()
            .gap_3()
            .flex_grow(1.0)
            .min_h_0()
            .child(list)
            .child(Separator::horizontal())
            .child(form)
    }

    fn render_registry_tab(&mut self, cx: &mut Context<Self>) -> Div {
        let query = self.registry_search_input.read(cx).value().to_string();
        let platform = current_platform_key();

        let (all_agents, existing_registry_ids, icon_paths): (
            Vec<RegistryAgent>,
            HashMap<String, String>,
            std::collections::BTreeMap<String, PathBuf>,
        ) = {
            let chat = self.chat.read(cx);
            let agents = chat
                .registry_cache
                .as_ref()
                .map(|idx| idx.agents.clone())
                .unwrap_or_default();
            let existing = chat
                .agent_profiles
                .profiles()
                .iter()
                .filter_map(|p| match &p.source {
                    AgentSource::Registry { registry_id, .. } => {
                        Some((registry_id.clone(), p.id.clone()))
                    }
                    AgentSource::Custom { .. } | AgentSource::Remote { .. } => None,
                })
                .collect();
            (agents, existing, chat.registry_icons.clone())
        };

        let total_count = all_agents.len();
        let filtered: Vec<RegistryAgent> = all_agents
            .into_iter()
            .filter(|a| a.matches_query(&query))
            .collect();
        let shown_count = filtered.len();

        let toolbar = h_flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_grow(1.0)
                    .child(Input::new(&self.registry_search_input)),
            )
            .child(
                Button::new("registry-refresh-btn")
                    .outline()
                    .small()
                    .cursor_pointer()
                    .icon(Icon::new(IconName::RefreshCw))
                    .loading(self.registry_loading)
                    .tooltip("Refresh ACP Registry")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.load_registry(true, cx);
                    })),
            );

        let meta_line = Label::new(format!(
            "Platform: {platform} · Showing {shown_count} of {total_count} registry agents"
        ))
        .id("registry-meta-line")
        .text_xs()
        .text_color(cx.theme().muted_foreground);

        let mut list = div()
            .flex()
            .flex_col()
            .gap_1p5()
            .flex_grow(1.0)
            .max_h(px(460.))
            .overflow_y_scrollbar();

        if self.registry_loading && total_count == 0 {
            list = list.child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .py_4()
                    .child(Spinner::new().small())
                    .child(
                        Label::new("Fetching official ACP Agent Registry...")
                            .id("registry-loading-label")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    ),
            );
        } else if filtered.is_empty() {
            let empty_msg = if total_count == 0 {
                "No registry agents loaded. Click Refresh to fetch the ACP Registry."
            } else {
                "No registry agents match your search."
            };
            list = list.child(
                Label::new(empty_msg)
                    .id("registry-empty-label")
                    .text_xs()
                    .text_color(cx.theme().muted_foreground),
            );
        } else {
            for (ix, agent) in filtered.into_iter().enumerate() {
                let badges = agent.distribution_badges(&platform);
                let supported = agent.is_supported_on(&platform);
                let existing_profile_id = existing_registry_ids.get(&agent.id).cloned();
                let is_added = existing_profile_id.is_some();
                let cache_status = self
                    .binary_cache_status
                    .get(&agent.id)
                    .copied()
                    .unwrap_or_default();
                let bin_cached = cache_status.is_cached;
                let cached_size = cache_status.size_bytes;
                let icon_path = icon_paths.get(&agent.id).cloned();
                let url = agent.primary_url().map(str::to_string);
                let license = agent.license.clone();

                let agent_for_add = agent.clone();
                let agent_for_connect = agent.clone();
                let existing_for_connect = existing_profile_id.clone();
                let agent_id_for_clear = agent.id.clone();

                let mut header = h_flex()
                    .items_center()
                    .flex_wrap()
                    .gap_1p5()
                    .when_some(icon_path, |d, path| {
                        d.child(
                            img(path)
                                .size(px(18.))
                                .rounded_sm()
                                .object_fit(ObjectFit::Contain),
                        )
                    })
                    .child(
                        Label::new(agent.name.clone())
                            .id(("registry-agent-name", ix))
                            .text_sm(),
                    )
                    .child(
                        Label::new(format!("v{}", agent.version))
                            .id(("registry-agent-ver", ix))
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    );

                let runner = agent.package_runner(&platform);
                for badge in badges {
                    header = header.child(Tag::secondary().xsmall().child(badge));
                }
                if !supported {
                    header = header.child(Tag::warning().outline().xsmall().child("Unsupported"));
                } else if let Some(runner) = runner
                    && self.command_availability.get(runner.program()) == Some(&false)
                {
                    header = header.child(missing_runner_tag(
                        ("registry-agent-missing-runner", ix),
                        &agent.name,
                        runner,
                    ));
                }
                if let Some(lic) = license {
                    header = header.child(Tag::secondary().outline().xsmall().child(lic));
                }
                if bin_cached {
                    let cache_label = if cached_size > 0 {
                        format!("Cached · {}", format_bytes(cached_size))
                    } else {
                        "Cached".to_string()
                    };
                    header = header.child(Tag::info().outline().xsmall().child(cache_label));
                }
                if is_added {
                    header = header.child(Tag::success().outline().xsmall().child("Added"));
                }

                let mut actions = h_flex().items_center().gap_1().flex_shrink_0();
                if bin_cached {
                    actions = actions.child(
                        Button::new(SharedString::from(format!(
                            "registry-agent-clear-cache-{ix}"
                        )))
                        .outline()
                        .xsmall()
                        .cursor_pointer()
                        .label("Clear cache")
                        .tooltip("Remove cached binary so it re-downloads on next connect")
                        .on_click(cx.listener(move |_this, _, _, cx| {
                            let agent_id = agent_id_for_clear.clone();
                            let agent_id_bg = agent_id.clone();
                            let cache_dir = default_cache_dir();
                            let bg = cx.background_executor().clone();
                            cx.spawn(async move |this, cx| {
                                let res = bg
                                    .spawn(async move {
                                        clear_cached_binaries(&cache_dir, &agent_id_bg)
                                    })
                                    .await;
                                let _ = this.update(cx, |view, cx| {
                                    match res {
                                        Ok(_) => {
                                            view.binary_cache_status
                                                .insert(agent_id, BinaryCacheStatus::default());
                                            view.refresh_binary_cache_status(cx);
                                        }
                                        Err(err) => {
                                            view.registry_error = Some(format!(
                                                "Failed to clear cached binary: {err}"
                                            ));
                                        }
                                    }
                                    cx.notify();
                                });
                            })
                            .detach();
                        })),
                    );
                }
                if let Some(link_url) = url {
                    actions = actions.child(
                        Button::new(SharedString::from(format!("registry-agent-link-{ix}")))
                            .outline()
                            .xsmall()
                            .cursor_pointer()
                            .label("Docs")
                            .tooltip(link_url.clone())
                            .on_click(move |_, _, cx| {
                                cx.open_url(&link_url);
                            }),
                    );
                }

                if !is_added {
                    actions = actions.child(
                        Button::new(SharedString::from(format!("registry-agent-add-{ix}")))
                            .outline()
                            .xsmall()
                            .cursor_pointer()
                            .disabled(!supported)
                            .label("Add")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let res = this.chat.update(cx, |chat, cx| {
                                    chat.ensure_registry_agent_profile(&agent_for_add, window, cx)
                                });
                                if let Err(err) = res {
                                    this.registry_error =
                                        Some(format!("Failed to add registry agent: {err}"));
                                }
                                cx.notify();
                            })),
                    );
                }

                actions = actions.child(
                    Button::new(SharedString::from(format!("registry-agent-connect-{ix}")))
                        .primary()
                        .xsmall()
                        .cursor_pointer()
                        .disabled(!supported)
                        .label(if is_added { "Connect" } else { "Add & Connect" })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let res = this.chat.update(cx, |chat, cx| -> anyhow::Result<()> {
                                let profile_id = if let Some(ref existing) = existing_for_connect {
                                    existing.clone()
                                } else {
                                    chat.ensure_registry_agent_profile(
                                        &agent_for_connect,
                                        window,
                                        cx,
                                    )?
                                };
                                chat.connect_profile_by_id(&profile_id, cx);
                                Ok(())
                            });
                            match res {
                                Ok(()) => window.close_sheet(cx),
                                Err(err) => {
                                    this.registry_error =
                                        Some(format!("Failed to add & connect agent: {err}"));
                                    cx.notify();
                                }
                            }
                        })),
                );

                list = list.child(
                    div()
                        .id(("registry-agent-row", ix))
                        .p_2()
                        .rounded_md()
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().secondary)
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(div().flex_grow(1.0).min_w_0().child(header))
                                .child(actions),
                        )
                        .when(!agent.description.is_empty(), |d| {
                            d.child(
                                Label::new(agent.description.clone())
                                    .id(("registry-agent-desc", ix))
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground),
                            )
                        }),
                );
            }
        }

        div()
            .flex()
            .flex_col()
            .gap_2()
            .flex_grow(1.0)
            .min_h_0()
            .child(toolbar)
            .child(meta_line)
            .when_some(self.registry_error.clone(), |d, err| {
                d.child(Alert::error("registry-load-error", err))
            })
            .child(list)
    }
}

impl Render for AgentsManagerView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (saved_count, registry_count) = {
            let chat = self.chat.read(cx);
            (
                chat.agent_profiles.profiles().len(),
                chat.registry_cache.as_ref().map(|r| r.agents.len()),
            )
        };

        let registry_label = match registry_count {
            Some(n) => format!("ACP Registry ({n})"),
            None => "ACP Registry".to_string(),
        };

        let tabs = h_flex()
            .gap_1()
            .p_1()
            .rounded_md()
            .bg(cx.theme().secondary)
            .child(
                Button::new("agents-tab-saved")
                    .small()
                    .cursor_pointer()
                    .map(|b| {
                        if self.active_tab == AgentsTab::Saved {
                            b.primary()
                        } else {
                            b.outline()
                        }
                    })
                    .label(format!("Saved Agents ({saved_count})"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.switch_tab(AgentsTab::Saved, cx);
                    })),
            )
            .child(
                Button::new("agents-tab-registry")
                    .small()
                    .cursor_pointer()
                    .map(|b| {
                        if self.active_tab == AgentsTab::Registry {
                            b.primary()
                        } else {
                            b.outline()
                        }
                    })
                    .label(registry_label)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.switch_tab(AgentsTab::Registry, cx);
                    })),
            );

        let body = match self.active_tab {
            AgentsTab::Saved => self.render_saved_tab(cx),
            AgentsTab::Registry => self.render_registry_tab(cx),
        };

        div()
            .flex()
            .flex_col()
            .gap_3()
            .size_full()
            .child(tabs)
            .child(body)
    }
}

/// Open the interactive "Manage Agents" slide-over sheet.
pub(crate) fn open_agents_manager_sheet(
    chat: Entity<ChatAI>,
    config_path: String,
    initial_commands: Vec<String>,
    window: &mut Window,
    cx: &mut Context<ChatAI>,
) {
    let manager_view = cx.new(|cx| AgentsManagerView::new(chat, initial_commands, window, cx));

    window.open_sheet(cx, move |sheet, _window, cx| {
        let path_for_copy = config_path.clone();
        sheet
            .title("Manage ACP Agents")
            .size(px(580.))
            .child(manager_view.clone())
            .footer(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        Label::new(config_path.clone())
                            .id("agents-config-path")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        Button::new("agents-copy-config-path")
                            .small()
                            .outline()
                            .cursor_pointer()
                            .label("Copy path")
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    path_for_copy.clone(),
                                ));
                            }),
                    ),
            )
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_binary_cache_statuses_maps_cached_and_uncached_agents() {
        let cache_dir =
            std::env::temp_dir().join(format!("chatai-agents-cache-status-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cache_dir);

        let agents: Vec<RegistryAgent> = serde_json::from_str(
            r#"[
                {
                    "id": "cached-agent",
                    "name": "Cached",
                    "version": "1.0.0",
                    "distribution": {
                        "binary": {
                            "linux-x86_64": {
                                "archive": "https://example.com/a.tar.gz",
                                "cmd": "./run"
                            }
                        }
                    }
                },
                {
                    "id": "uncached-agent",
                    "name": "Uncached",
                    "version": "1.0.0",
                    "distribution": {
                        "binary": {
                            "linux-x86_64": {
                                "archive": "https://example.com/b.tar.gz",
                                "cmd": "./run"
                            }
                        }
                    }
                }
            ]"#,
        )
        .unwrap();

        let install_dir = cache_dir
            .join("binaries")
            .join("cached-agent")
            .join("1.0.0");
        std::fs::create_dir_all(&install_dir).unwrap();
        std::fs::write(install_dir.join(".installed"), b"1.0.0").unwrap();
        std::fs::write(install_dir.join("run"), b"#!/bin/sh\necho hi\n").unwrap();

        let statuses = compute_binary_cache_statuses(&cache_dir, &agents, "linux-x86_64");
        assert_eq!(
            statuses.get("cached-agent"),
            Some(&BinaryCacheStatus {
                is_cached: true,
                size_bytes: 5 + 18,
            })
        );
        assert_eq!(
            statuses.get("uncached-agent"),
            Some(&BinaryCacheStatus {
                is_cached: false,
                size_bytes: 0,
            })
        );

        let _ = std::fs::remove_dir_all(&cache_dir);
    }
}
