//! Session setup sheet for ACP v2 `additional_directories`, `system_prompt`, and `mcp_servers`,
//! including an integrated Official MCP Registry (`v0.1`) browser and preset configurator.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use gpui_kit::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, PathPromptOptions, Render, SharedString, Styled as _, TestSupportExt as _,
    Window,
    component::{
        ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _,
        alert::Alert,
        button::*,
        h_flex,
        input::{Input, InputEvent, InputState, Textarea, TextareaState},
        label::Label,
        scroll::ScrollableElement as _,
        separator::Separator,
        spinner::Spinner,
        switch::Switch,
        tag::Tag,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};
use mcp_registry::{
    ConfigField, ListServersParams, McpRegistryClient, ResolveValues, ResolvedServer, ServerDetail,
    ServerResponse, collect_option_fields, preferred_option, resolve_server,
};

use agentpool_core::{
    services::agent::{
        McpServerConfig, SessionCapabilitiesInfo, SessionSetupOptions, format_args_line,
        is_command_available, parse_args_line,
    },
    settings::McpServerPreset,
};

use crate::chat::ChatAI;

const MCP_REGISTRY_PAGE_LIMIT: u32 = 30;
const MCP_RUNTIMES: [&str; 4] = ["npx", "uvx", "docker", "dnx"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetupTab {
    Configured,
    Registry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpAddMode {
    Stdio,
    Http,
    Acp,
}

struct PendingRegistryConfig {
    server: ServerDetail,
    fields: Vec<(ConfigField, Entity<InputState>)>,
    use_acp_tunnel: bool,
    error: Option<String>,
}

/// Convert a resolved [`mcp_registry::ResolvedServer`] into an `agentpool-rs` [`McpServerConfig`].
pub(crate) fn resolved_server_to_mcp_config(
    name: String,
    resolved: ResolvedServer,
    use_acp_tunnel: bool,
) -> McpServerConfig {
    match resolved {
        ResolvedServer::Stdio { command, args, env } => {
            if use_acp_tunnel {
                McpServerConfig::Acp {
                    name,
                    command: PathBuf::from(command),
                    args,
                    env,
                }
            } else {
                McpServerConfig::Stdio {
                    name,
                    command: PathBuf::from(command),
                    args,
                    env,
                }
            }
        }
        ResolvedServer::Http { url, headers, .. } => McpServerConfig::Http { name, url, headers },
    }
}

/// Compact display name used as the preset identifier when adding a server from the MCP Registry.
fn registry_preset_name(server: &ServerDetail) -> String {
    let short = server
        .name
        .rsplit_once('/')
        .map(|(_, tail)| tail)
        .filter(|s| !s.is_empty())
        .unwrap_or(&server.name);
    short.to_string()
}

struct SessionSetupView {
    chat: Entity<ChatAI>,
    active_tab: SetupTab,
    additional_directories: Vec<PathBuf>,
    system_prompt_input: Entity<TextareaState>,
    workspace_mcp_enabled: bool,
    workspace_mcp_allow_delegation: bool,
    mcp_presets: Vec<McpServerPreset>,
    mcp_mode: McpAddMode,
    mcp_name_input: Entity<InputState>,
    mcp_command_or_url_input: Entity<InputState>,
    mcp_args_input: Entity<InputState>,
    mcp_error: Option<String>,
    // MCP Registry browser state
    registry_search_input: Entity<InputState>,
    registry_loading: bool,
    registry_error: Option<String>,
    registry_request_gen: u64,
    registry_active_query: String,
    pending_registry_config: Option<PendingRegistryConfig>,
    /// Cached `$PATH` availability for `npx`, `uvx`, `docker`, `dnx` (computed off-thread).
    runtime_availability: HashMap<String, bool>,
}

impl SessionSetupView {
    fn new(
        chat: Entity<ChatAI>,
        initial: SessionSetupOptions,
        mut initial_presets: Vec<McpServerPreset>,
        initial_allow_delegation: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        for server in initial.mcp_servers {
            if !initial_presets.iter().any(|p| p.name() == server.name()) {
                initial_presets.push(McpServerPreset::enabled(server));
            }
        }
        let initial_prompt = initial.system_prompt.unwrap_or_default();
        let system_prompt_input = cx.new(|cx| {
            let mut s = TextareaState::new(window, cx)
                .auto_grow(2, 5)
                .soft_wrap(true)
                .placeholder(
                    "Optional instructions appended to the agent's system prompt (when session.systemPrompt is supported)",
                );
            if !initial_prompt.is_empty() {
                s.set_value(&initial_prompt, window, cx);
            }
            s
        });
        let mcp_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Server name (e.g. filesystem)"));
        let mcp_command_or_url_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Command (e.g. npx) or https://... URL")
        });
        let mcp_args_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Stdio args (e.g. -y @modelcontextprotocol/server-filesystem .)")
        });
        let registry_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Search Official MCP Registry (e.g. filesystem, github, postgres)...")
        });

        cx.subscribe_in(
            &registry_search_input,
            window,
            |this, _entity, event: &InputEvent, _window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    this.fetch_registry_page(false, cx);
                }
                InputEvent::Change => {
                    cx.notify();
                }
                _ => {}
            },
        )
        .detach();

        let workspace_mcp_enabled = initial.workspace_mcp.is_some();
        let mut view = Self {
            chat,
            active_tab: SetupTab::Configured,
            additional_directories: initial.additional_directories,
            system_prompt_input,
            workspace_mcp_enabled,
            workspace_mcp_allow_delegation: initial_allow_delegation,
            mcp_presets: initial_presets,
            mcp_mode: McpAddMode::Stdio,
            mcp_name_input,
            mcp_command_or_url_input,
            mcp_args_input,
            mcp_error: None,
            registry_search_input,
            registry_loading: false,
            registry_error: None,
            registry_request_gen: 0,
            registry_active_query: String::new(),
            pending_registry_config: None,
            runtime_availability: HashMap::new(),
        };
        view.probe_runtime_availability(cx);
        view
    }

    fn probe_runtime_availability(&mut self, cx: &mut Context<Self>) {
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let map = bg
                .spawn(async move {
                    let mut out = HashMap::with_capacity(MCP_RUNTIMES.len());
                    for bin in MCP_RUNTIMES {
                        out.insert(bin.to_string(), is_command_available(Path::new(bin)));
                    }
                    out
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.runtime_availability = map;
                cx.notify();
            });
        })
        .detach();
    }

    fn switch_tab(&mut self, tab: SetupTab, cx: &mut Context<Self>) {
        self.active_tab = tab;
        if tab == SetupTab::Registry
            && self.chat.read(cx).mcp_registry_cache.is_empty()
            && !self.registry_loading
        {
            self.fetch_registry_page(false, cx);
        }
        cx.notify();
    }

    fn fetch_registry_page(&mut self, append: bool, cx: &mut Context<Self>) {
        let query = self
            .registry_search_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let (cursor, base_url) = {
            let chat = self.chat.read(cx);
            let cursor = if append {
                chat.mcp_registry_next_cursor.clone()
            } else {
                None
            };
            (cursor, chat.mcp_registry_base_url.clone())
        };
        if append && cursor.is_none() {
            return;
        }

        self.registry_request_gen = self.registry_request_gen.wrapping_add(1);
        let generation = self.registry_request_gen;
        self.registry_loading = true;
        self.registry_error = None;
        if !append {
            self.registry_active_query = query.clone();
            self.pending_registry_config = None;
        }
        cx.notify();

        let chat = self.chat.clone();
        let search_query = if append {
            self.registry_active_query.clone()
        } else {
            query
        };

        cx.spawn(async move |this, cx| {
            let result = smol::unblock(move || {
                let client = match base_url {
                    Some(url) => McpRegistryClient::with_base_url(url),
                    None => McpRegistryClient::new(),
                };
                let mut params = ListServersParams::latest().with_limit(MCP_REGISTRY_PAGE_LIMIT);
                if !search_query.is_empty() {
                    params = params.with_search(search_query);
                }
                if let Some(c) = cursor {
                    params = params.with_cursor(c);
                }
                client.list_servers(&params)
            })
            .await;

            let _ = this.update(cx, |view, cx| {
                if view.registry_request_gen != generation {
                    return;
                }
                view.registry_loading = false;
                match result {
                    Ok(page) => {
                        let active_entries: Vec<ServerResponse> = page
                            .servers
                            .into_iter()
                            .filter(|entry| entry.is_active())
                            .collect();
                        chat.update(cx, |c, cx| {
                            if append {
                                for entry in active_entries {
                                    if !c
                                        .mcp_registry_cache
                                        .iter()
                                        .any(|e| e.server.name == entry.server.name)
                                    {
                                        c.mcp_registry_cache.push(entry);
                                    }
                                }
                            } else {
                                c.mcp_registry_cache = active_entries;
                            }
                            c.mcp_registry_next_cursor = page.metadata.next_cursor;
                            cx.notify();
                        });
                        view.registry_error = None;
                    }
                    Err(err) => {
                        view.registry_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn begin_add_registry_server(
        &mut self,
        server: ServerDetail,
        can_mcp_acp: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(opt) = preferred_option(&server) else {
            self.registry_error = Some(format!(
                "`{}` has no supported package or remote transport.",
                server.name
            ));
            cx.notify();
            return;
        };
        let fields = collect_option_fields(opt);
        let has_required = fields.iter().any(|f| f.is_required && f.default.is_none());

        if !has_required {
            match resolve_server(&server, &ResolveValues::new()) {
                Ok(resolved) => {
                    let use_acp = can_mcp_acp && matches!(resolved, ResolvedServer::Stdio { .. });
                    let preset_name = registry_preset_name(&server);
                    let cfg = resolved_server_to_mcp_config(preset_name.clone(), resolved, use_acp);
                    self.mcp_presets.retain(|p| p.name() != preset_name);
                    self.mcp_presets.push(McpServerPreset::enabled(cfg));
                    self.registry_error = None;
                    cx.notify();
                    return;
                }
                Err(_) => {
                    // Fall through to interactive config panel if resolution needed input.
                }
            }
        }

        let field_inputs: Vec<(ConfigField, Entity<InputState>)> = fields
            .into_iter()
            .map(|field| {
                let placeholder = field
                    .placeholder
                    .clone()
                    .or_else(|| field.default.clone())
                    .or_else(|| field.description.clone())
                    .unwrap_or_else(|| {
                        if field.is_secret {
                            "Secret value".to_string()
                        } else {
                            format!("Enter {}", field.label)
                        }
                    });
                let default_val = field.default.clone();
                let state = cx.new(|cx| {
                    let mut input = InputState::new(window, cx).placeholder(placeholder);
                    if let Some(def) = default_val {
                        input.set_value(&def, window, cx);
                    }
                    input
                });
                (field, state)
            })
            .collect();

        let is_stdio = matches!(opt, mcp_registry::ServerOption::Package(_));
        self.pending_registry_config = Some(PendingRegistryConfig {
            server,
            fields: field_inputs,
            use_acp_tunnel: can_mcp_acp && is_stdio,
            error: None,
        });
        cx.notify();
    }

    fn confirm_pending_registry_config(&mut self, cx: &mut Context<Self>) {
        let Some(pending) = self.pending_registry_config.as_mut() else {
            return;
        };
        let mut values = ResolveValues::new();
        for (field, input) in &pending.fields {
            let val = input.read(cx).value().trim().to_string();
            if !val.is_empty() {
                values.values.insert(field.key.clone(), val);
            }
        }
        match resolve_server(&pending.server, &values) {
            Ok(resolved) => {
                let preset_name = registry_preset_name(&pending.server);
                let cfg = resolved_server_to_mcp_config(
                    preset_name.clone(),
                    resolved,
                    pending.use_acp_tunnel,
                );
                self.mcp_presets.retain(|p| p.name() != preset_name);
                self.mcp_presets.push(McpServerPreset::enabled(cfg));
                self.pending_registry_config = None;
                self.registry_error = None;
                cx.notify();
            }
            Err(err) => {
                pending.error = Some(err.to_string());
                cx.notify();
            }
        }
    }

    fn build_options(&self, cx: &App) -> (SessionSetupOptions, Vec<McpServerPreset>) {
        let raw_prompt = self.system_prompt_input.read(cx).text().to_string();
        let system_prompt = (!raw_prompt.trim().is_empty()).then_some(raw_prompt);
        let enabled_servers = self
            .mcp_presets
            .iter()
            .filter(|preset| preset.enabled)
            .map(|preset| preset.server.clone())
            .collect();
        (
            SessionSetupOptions {
                additional_directories: self.additional_directories.clone(),
                system_prompt,
                mcp_servers: enabled_servers,
                workspace_mcp: None,
                local_tools: false,
                local_tools_trust_agent: false,
            },
            self.mcp_presets.clone(),
        )
    }

    fn on_add_directory(&mut self, cx: &mut Context<Self>) {
        let options = PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some("Select additional workspace directories".into()),
        };
        let rx = cx.prompt_for_paths(options);
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                cx.update(|cx| {
                    let _ = this.update(cx, |view, cx| {
                        for path in paths {
                            if !view.additional_directories.contains(&path) {
                                view.additional_directories.push(path);
                            }
                        }
                        cx.notify();
                    });
                });
            }
        })
        .detach();
    }

    fn add_mcp_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.mcp_name_input.read(cx).value().trim().to_string();
        let target = self
            .mcp_command_or_url_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let args_raw = self.mcp_args_input.read(cx).value().to_string();

        if name.is_empty() {
            self.mcp_error = Some("Enter a name for the MCP server.".to_string());
            cx.notify();
            return;
        }
        if target.is_empty() {
            self.mcp_error = Some(match self.mcp_mode {
                McpAddMode::Stdio | McpAddMode::Acp => {
                    "Enter a stdio executable/command.".to_string()
                }
                McpAddMode::Http => "Enter an HTTP MCP server URL.".to_string(),
            });
            cx.notify();
            return;
        }

        let server = match self.mcp_mode {
            McpAddMode::Stdio => McpServerConfig::Stdio {
                name: name.clone(),
                command: PathBuf::from(target),
                args: parse_args_line(&args_raw),
                env: BTreeMap::new(),
            },
            McpAddMode::Http => McpServerConfig::Http {
                name: name.clone(),
                url: target,
                headers: BTreeMap::new(),
            },
            McpAddMode::Acp => McpServerConfig::Acp {
                name: name.clone(),
                command: PathBuf::from(target),
                args: parse_args_line(&args_raw),
                env: BTreeMap::new(),
            },
        };

        self.mcp_presets.retain(|p| p.name() != name);
        self.mcp_presets.push(McpServerPreset::enabled(server));
        self.mcp_error = None;
        self.mcp_name_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.mcp_command_or_url_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.mcp_args_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    fn render_configured_tab(
        &mut self,
        is_connected: bool,
        caps: &SessionCapabilitiesInfo,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let can_add_dirs = caps.can_additional_directories;
        let can_sys_prompt = caps.can_system_prompt;
        let can_mcp_stdio = caps.can_mcp_stdio;
        let can_mcp_http = caps.can_mcp_http;
        let can_mcp_acp = caps.can_mcp_acp;
        let mut dirs_list = div().flex().flex_col().gap_1();
        if self.additional_directories.is_empty() {
            dirs_list = dirs_list.child(
                Label::new("No additional workspace roots configured.")
                    .id("setup-dirs-empty")
                    .text_xs()
                    .text_color(cx.theme().muted_foreground),
            );
        } else {
            for (ix, dir) in self.additional_directories.iter().enumerate() {
                dirs_list = dirs_list.child(
                    div()
                        .id(("setup-dir-row", ix))
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .bg(cx.theme().secondary)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            Label::new(dir.display().to_string())
                                .id(("setup-dir-path", ix))
                                .text_xs(),
                        )
                        .child(
                            Button::new(SharedString::from(format!("setup-dir-remove-{ix}")))
                                .xsmall()
                                .ghost()
                                .cursor_pointer()
                                .icon(Icon::new(IconName::Close))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if ix < this.additional_directories.len() {
                                        this.additional_directories.remove(ix);
                                        cx.notify();
                                    }
                                })),
                        ),
                );
            }
        }

        let mut mcp_list = div().flex().flex_col().gap_1();
        if self.mcp_presets.is_empty() {
            mcp_list = mcp_list.child(
                Label::new(
                    "No client-side MCP server presets saved. Add one manually below or browse the MCP Registry tab.",
                )
                .id("setup-mcp-empty")
                .text_xs()
                .text_color(cx.theme().muted_foreground),
            );
        } else {
            for (ix, preset) in self.mcp_presets.iter().enumerate() {
                let server = &preset.server;
                let enabled = preset.enabled;
                let (kind_tag, is_acp, summary) = match server {
                    McpServerConfig::Stdio { command, args, .. } => {
                        let cmd = if args.is_empty() {
                            command.display().to_string()
                        } else {
                            format!("{} {}", command.display(), format_args_line(args))
                        };
                        ("stdio", false, cmd)
                    }
                    McpServerConfig::Http { url, .. } => ("http", false, url.clone()),
                    McpServerConfig::Acp { command, args, .. } => {
                        let cmd = if args.is_empty() {
                            command.display().to_string()
                        } else {
                            format!("{} {}", command.display(), format_args_line(args))
                        };
                        ("acp", true, cmd)
                    }
                };
                mcp_list = mcp_list.child(
                    div()
                        .id(("setup-mcp-row", ix))
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .bg(cx.theme().secondary)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex_grow(1.0)
                                .min_w_0()
                                .when(!enabled, |d| d.opacity(0.6))
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            Label::new(server.name().to_string())
                                                .id(("setup-mcp-name", ix))
                                                .text_xs(),
                                        )
                                        .child(if is_acp {
                                            Tag::info().outline().xsmall().child(kind_tag)
                                        } else {
                                            Tag::secondary().xsmall().child(kind_tag)
                                        })
                                        .when(!enabled, |d| {
                                            d.child(Tag::secondary().xsmall().child("off"))
                                        }),
                                )
                                .child(
                                    Label::new(summary)
                                        .id(("setup-mcp-detail", ix))
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground),
                                ),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    Switch::new(SharedString::from(format!(
                                        "setup-mcp-toggle-{ix}"
                                    )))
                                    .xsmall()
                                    .checked(enabled)
                                    .on_click(cx.listener(move |this, checked, _, cx| {
                                        if let Some(p) = this.mcp_presets.get_mut(ix) {
                                            p.enabled = *checked;
                                            cx.notify();
                                        }
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "setup-mcp-remove-{ix}"
                                    )))
                                    .xsmall()
                                    .ghost()
                                    .cursor_pointer()
                                    .icon(Icon::new(IconName::Close))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if ix < this.mcp_presets.len() {
                                            this.mcp_presets.remove(ix);
                                            cx.notify();
                                        }
                                    })),
                                ),
                        ),
                );
            }
        }

        let workspace_mcp_enabled = self.workspace_mcp_enabled;
        let workspace_mcp_allow_delegation = self.workspace_mcp_allow_delegation;
        let workspace_mcp_http_url = self
            .chat
            .read(cx)
            .workspace_mcp_http
            .as_ref()
            .map(|h| h.url().to_string());
        let workspace_mcp_transport = if !workspace_mcp_enabled {
            "Off".to_string()
        } else if is_connected && can_mcp_acp {
            "MCP-over-ACP (in-process)".to_string()
        } else if is_connected && can_mcp_http {
            "Loopback HTTP".to_string()
        } else if is_connected {
            "Not advertised by agent".to_string()
        } else {
            "Auto (ACP / Loopback HTTP)".to_string()
        };

        let workspace_mcp_card = div()
            .id("setup-workspace-mcp-card")
            .test_support()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(if workspace_mcp_enabled {
                cx.theme().primary.opacity(0.45)
            } else {
                cx.theme().border
            })
            .bg(cx.theme().secondary)
            .flex()
            .flex_col()
            .gap_1()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                Switch::new("setup-workspace-mcp-toggle")
                                    .small()
                                    .checked(workspace_mcp_enabled)
                                    .label("Built-in agentpool-workspace MCP")
                                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                        this.workspace_mcp_enabled = *checked;
                                        cx.notify();
                                    })),
                            )
                            .child(if workspace_mcp_enabled {
                                Tag::info().outline().xsmall().child(workspace_mcp_transport)
                            } else {
                                Tag::secondary().xsmall().child(workspace_mcp_transport)
                            }),
                    ),
            )
            .child(
                Label::new(
                    "Exposes live workspace tools (list_connections, list_sessions, read_session, list_agent_profiles, open_file_in_viewer, open_session_in_split, notify_user) to connected agents.",
                )
                .id("setup-workspace-mcp-desc")
                .text_xs()
                .text_color(cx.theme().muted_foreground),
            )
            .when(workspace_mcp_enabled, |d| {
                d.child(
                    div()
                        .pt_1()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            Switch::new("setup-workspace-mcp-delegation-toggle")
                                .small()
                                .checked(workspace_mcp_allow_delegation)
                                .label("Allow cross-agent delegation (ask_agent, cancel_agent_task)")
                                .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                    this.workspace_mcp_allow_delegation = *checked;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Label::new(
                                "Delegated child turns never receive workspace MCP tools (depth = 1 guard) and stream visibly in split panes.",
                            )
                            .id("setup-workspace-mcp-delegation-desc")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                        ),
                )
            })
            .when_some(
                workspace_mcp_enabled.then_some(workspace_mcp_http_url).flatten(),
                |d, url| {
                    d.child(
                        Label::new(format!("Loopback fallback: {url} (Bearer token protected)"))
                            .id("setup-workspace-mcp-url")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    )
                },
            );

        let mcp_mode = self.mcp_mode;
        let mcp_section = div()
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(Label::new("MCP Servers").id("setup-mcp-heading").text_sm())
                            .when(
                                is_connected && !can_mcp_stdio && !can_mcp_http && !can_mcp_acp,
                                |d| {
                                    d.child(
                                        Tag::secondary().xsmall().child("Not advertised by agent"),
                                    )
                                },
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new("setup-mcp-mode-stdio")
                                    .xsmall()
                                    .cursor_pointer()
                                    .map(|b| {
                                        if mcp_mode == McpAddMode::Stdio {
                                            b.primary()
                                        } else {
                                            b.outline()
                                        }
                                    })
                                    .label("Stdio")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.mcp_mode = McpAddMode::Stdio;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("setup-mcp-mode-http")
                                    .xsmall()
                                    .cursor_pointer()
                                    .map(|b| {
                                        if mcp_mode == McpAddMode::Http {
                                            b.primary()
                                        } else {
                                            b.outline()
                                        }
                                    })
                                    .label("HTTP")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.mcp_mode = McpAddMode::Http;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("setup-mcp-mode-acp")
                                    .xsmall()
                                    .cursor_pointer()
                                    .map(|b| {
                                        if mcp_mode == McpAddMode::Acp {
                                            b.primary()
                                        } else {
                                            b.outline()
                                        }
                                    })
                                    .label("ACP tunnel")
                                    .tooltip(
                                        "Host stdio MCP server locally and tunnel via mcp/message",
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.mcp_mode = McpAddMode::Acp;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(workspace_mcp_card)
            .child(mcp_list)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(Input::new(&self.mcp_name_input))
                    .child(Input::new(&self.mcp_command_or_url_input))
                    .when(mcp_mode != McpAddMode::Http, |d| {
                        d.child(Input::new(&self.mcp_args_input))
                    })
                    .when_some(self.mcp_error.clone(), |d, err| {
                        d.child(Alert::error("setup-mcp-error", err))
                    })
                    .child(
                        h_flex().justify_end().child(
                            Button::new("setup-mcp-add")
                                .xsmall()
                                .outline()
                                .cursor_pointer()
                                .icon(Icon::new(IconName::Plus))
                                .label("Add MCP server")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.add_mcp_server(window, cx);
                                })),
                        ),
                    ),
            );

        div()
            .flex()
            .flex_col()
            .gap_2p5()
            .flex_grow(1.0)
            .min_h_0()
            .overflow_y_scrollbar()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        Label::new("Additional Directories")
                                            .id("setup-dirs-heading")
                                            .text_sm(),
                                    )
                                    .when(is_connected && !can_add_dirs, |d| {
                                        d.child(
                                            Tag::secondary()
                                                .xsmall()
                                                .child("Not advertised by agent"),
                                        )
                                    }),
                            )
                            .child(
                                Button::new("setup-add-dir")
                                    .xsmall()
                                    .outline()
                                    .cursor_pointer()
                                    .icon(Icon::new(IconName::Plus))
                                    .label("Add folder")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.on_add_directory(cx);
                                    })),
                            ),
                    )
                    .child(dirs_list),
            )
            .child(Separator::horizontal())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                Label::new("System Prompt (Append)")
                                    .id("setup-sysprompt-heading")
                                    .text_sm(),
                            )
                            .when(is_connected && !can_sys_prompt, |d| {
                                d.child(Tag::secondary().xsmall().child("Not advertised by agent"))
                            }),
                    )
                    .child(Textarea::new(&self.system_prompt_input)),
            )
            .child(Separator::horizontal())
            .child(mcp_section)
            .into_any_element()
    }

    fn render_registry_tab(
        &mut self,
        can_mcp_acp: bool,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let search_val = self.registry_search_input.read(cx).value().to_string();
        let (cached_servers, has_next_cursor) = {
            let chat = self.chat.read(cx);
            (
                chat.mcp_registry_cache.clone(),
                chat.mcp_registry_next_cursor.is_some(),
            )
        };

        let filtered: Vec<ServerResponse> = cached_servers
            .into_iter()
            .filter(|entry| entry.server.matches_query(&search_val))
            .collect();

        let toolbar = h_flex()
            .items_center()
            .gap_1p5()
            .child(
                div()
                    .id("setup-mcp-registry-search")
                    .flex_grow(1.0)
                    .child(Input::new(&self.registry_search_input).cleanable(true)),
            )
            .child(
                Button::new("setup-mcp-registry-search-btn")
                    .small()
                    .primary()
                    .cursor_pointer()
                    .icon(Icon::new(IconName::Search))
                    .label("Search")
                    .loading(self.registry_loading)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.fetch_registry_page(false, cx);
                    })),
            )
            .child(
                Button::new("setup-mcp-registry-refresh")
                    .small()
                    .outline()
                    .cursor_pointer()
                    .icon(Icon::new(IconName::RefreshCw))
                    .tooltip("Reload from registry.modelcontextprotocol.io")
                    .disabled(self.registry_loading)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.fetch_registry_page(false, cx);
                    })),
            );

        let pending_panel = self.pending_registry_config.as_ref().map(|pending| {
            let mut form = div()
                .id("setup-mcp-registry-config-panel")
                .test_support()
                .p_2p5()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().accent)
                .bg(cx.theme().secondary)
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .child(
                            Label::new(format!("Configure {}", pending.server.display_title()))
                                .id("setup-mcp-reg-config-title")
                                .text_sm(),
                        )
                        .child(
                            Button::new("setup-mcp-registry-cancel-config")
                                .xsmall()
                                .ghost()
                                .cursor_pointer()
                                .icon(Icon::new(IconName::Close))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.pending_registry_config = None;
                                    cx.notify();
                                })),
                        ),
                );

            for (f_ix, (field, input)) in pending.fields.iter().enumerate() {
                form = form.child(
                    div()
                        .id(("setup-mcp-reg-field", f_ix))
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    Label::new(field.label.clone())
                                        .id(("setup-mcp-reg-field-label", f_ix))
                                        .text_xs(),
                                )
                                .when(field.is_required, |d| {
                                    d.child(Tag::warning().outline().xsmall().child("Required"))
                                })
                                .when(field.is_secret, |d| {
                                    d.child(Tag::secondary().outline().xsmall().child("Secret"))
                                }),
                        )
                        .when_some(field.description.clone(), |d, desc| {
                            d.child(
                                Label::new(desc)
                                    .id(("setup-mcp-reg-field-desc", f_ix))
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground),
                            )
                        })
                        .child(
                            div()
                                .id(("setup-mcp-reg-field-input", f_ix))
                                .test_support()
                                .child(Input::new(input).small()),
                        ),
                );
            }

            if can_mcp_acp
                && matches!(
                    preferred_option(&pending.server),
                    Some(mcp_registry::ServerOption::Package(_))
                )
            {
                form = form.child(
                    Switch::new("setup-mcp-registry-use-acp")
                        .small()
                        .checked(pending.use_acp_tunnel)
                        .label("Tunnel stdio server over ACP (mcp/message)")
                        .on_change(cx.listener(|this, checked, _, cx| {
                            if let Some(p) = this.pending_registry_config.as_mut() {
                                p.use_acp_tunnel = *checked;
                                cx.notify();
                            }
                        })),
                );
            }

            if let Some(err) = pending.error.clone() {
                form = form.child(Alert::error("setup-mcp-reg-config-error", err));
            }

            form.child(
                h_flex().justify_end().gap_2().child(
                    Button::new("setup-mcp-registry-confirm")
                        .small()
                        .primary()
                        .cursor_pointer()
                        .icon(Icon::new(IconName::Plus))
                        .label("Add to Presets")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirm_pending_registry_config(cx);
                        })),
                ),
            )
        });

        let mut list = div()
            .flex()
            .flex_col()
            .gap_1p5()
            .flex_grow(1.0)
            .min_h_0()
            .max_h(px(400.))
            .overflow_y_scrollbar();

        if self.registry_loading && filtered.is_empty() {
            list = list.child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .py_4()
                    .child(Spinner::new().small())
                    .child(
                        Label::new("Querying Official MCP Registry...")
                            .id("mcp-registry-loading")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    ),
            );
        } else if filtered.is_empty() {
            list = list.child(
                Label::new("No matching MCP servers found. Press Enter or click Search to query the registry.")
                    .id("mcp-registry-empty")
                    .text_xs()
                    .text_color(cx.theme().muted_foreground),
            );
        } else {
            for (ix, entry) in filtered.into_iter().enumerate() {
                let server = entry.server;
                let preset_name = registry_preset_name(&server);
                let is_added = self.mcp_presets.iter().any(|p| p.name() == preset_name);
                let opt = preferred_option(&server);
                let supported = opt.is_some();
                let badges = server.transport_badges();
                let missing_runtime = opt
                    .and_then(|o| o.required_runtime().map(str::to_string))
                    .filter(|rt| self.runtime_availability.get(rt) == Some(&false));
                let required_count = opt
                    .map(|o| {
                        collect_option_fields(o)
                            .into_iter()
                            .filter(|f| f.is_required && f.default.is_none())
                            .count()
                    })
                    .unwrap_or(0);
                let url = server.primary_url().map(str::to_string);
                let title = server.display_title().to_string();
                let name = server.name.clone();
                let version = server.version.clone();
                let description = server.description.clone();
                let server_for_add = server.clone();

                let mut header = h_flex()
                    .items_center()
                    .flex_wrap()
                    .gap_1()
                    .child(Label::new(title).id(("mcp-registry-title", ix)).text_sm())
                    .when(!version.is_empty(), |d| {
                        d.child(
                            Label::new(format!("v{version}"))
                                .id(("mcp-registry-ver", ix))
                                .text_xs()
                                .text_color(cx.theme().muted_foreground),
                        )
                    });

                for badge in badges {
                    header = header.child(Tag::secondary().xsmall().child(badge));
                }
                if let Some(rt) = missing_runtime {
                    header = header.child(
                        Tag::warning()
                            .outline()
                            .xsmall()
                            .child(format!("Needs {rt}")),
                    );
                }
                if required_count > 0 {
                    header = header.child(
                        Tag::secondary()
                            .outline()
                            .xsmall()
                            .child(format!("{required_count} required")),
                    );
                }
                if is_added {
                    header = header.child(Tag::success().outline().xsmall().child("Added"));
                }

                list = list.child(
                    div()
                        .id(("mcp-registry-row", ix))
                        .test_support()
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
                                .justify_between()
                                .items_start()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_grow(1.0)
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap_0p5()
                                        .child(header)
                                        .child(
                                            Label::new(name)
                                                .id(("mcp-registry-id", ix))
                                                .text_xs()
                                                .text_color(cx.theme().muted_foreground),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_1()
                                        .flex_shrink_0()
                                        .when_some(url, |d, href| {
                                            d.child(
                                                Button::new(SharedString::from(format!(
                                                    "mcp-registry-docs-{ix}"
                                                )))
                                                .ghost()
                                                .xsmall()
                                                .cursor_pointer()
                                                .icon(Icon::new(IconName::ExternalLink))
                                                .tooltip(href.clone())
                                                .on_click(move |_, _, cx| {
                                                    cx.open_url(&href);
                                                }),
                                            )
                                        })
                                        .child(
                                            Button::new(SharedString::from(format!(
                                                "setup-mcp-registry-add-{ix}"
                                            )))
                                            .xsmall()
                                            .cursor_pointer()
                                            .map(
                                                |b| {
                                                    if is_added { b.outline() } else { b.primary() }
                                                },
                                            )
                                            .disabled(!supported)
                                            .label(if required_count > 0 {
                                                "Configure"
                                            } else if is_added {
                                                "Update"
                                            } else {
                                                "Add"
                                            })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.begin_add_registry_server(
                                                    server_for_add.clone(),
                                                    can_mcp_acp,
                                                    window,
                                                    cx,
                                                );
                                            })),
                                        ),
                                ),
                        )
                        .when(!description.trim().is_empty(), |d| {
                            d.child(
                                Label::new(description)
                                    .id(("mcp-registry-desc", ix))
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground),
                            )
                        }),
                );
            }

            if has_next_cursor {
                list = list.child(
                    div().pt_1().child(
                        Button::new("setup-mcp-registry-load-more")
                            .xsmall()
                            .outline()
                            .cursor_pointer()
                            .w_full()
                            .loading(self.registry_loading)
                            .label("Load more servers")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.fetch_registry_page(true, cx);
                            })),
                    ),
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
            .when_some(self.registry_error.clone(), |d, err| {
                d.child(Alert::error("mcp-registry-error", err))
            })
            .when_some(pending_panel, |d, panel| d.child(panel))
            .child(list)
            .into_any_element()
    }
}

impl Render for SessionSetupView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (is_connected, caps) = {
            let chat = self.chat.read(cx);
            (
                chat.active_connection().is_connected(),
                chat.capabilities().clone(),
            )
        };
        let can_mcp_acp = caps.can_mcp_acp;

        let active_tab = self.active_tab;
        let preset_count = self.mcp_presets.len();

        let tabs = h_flex()
            .items_center()
            .gap_1p5()
            .child(
                Button::new("setup-tab-configured")
                    .small()
                    .cursor_pointer()
                    .map(|b| {
                        if active_tab == SetupTab::Configured {
                            b.primary()
                        } else {
                            b.outline()
                        }
                    })
                    .label(format!("Context & Presets ({preset_count})"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.switch_tab(SetupTab::Configured, cx);
                    })),
            )
            .child(
                Button::new("setup-tab-registry")
                    .small()
                    .cursor_pointer()
                    .map(|b| {
                        if active_tab == SetupTab::Registry {
                            b.primary()
                        } else {
                            b.outline()
                        }
                    })
                    .label("MCP Registry")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.switch_tab(SetupTab::Registry, cx);
                    })),
            );

        let body = match active_tab {
            SetupTab::Configured => self.render_configured_tab(is_connected, &caps, cx),
            SetupTab::Registry => self.render_registry_tab(can_mcp_acp, cx),
        };

        let footer = h_flex()
            .justify_end()
            .gap_2()
            .pt_1()
            .child(
                Button::new("setup-save")
                    .small()
                    .outline()
                    .cursor_pointer()
                    .label("Save")
                    .on_click(cx.listener(|this, _, window, cx| {
                        let (opts, presets) = this.build_options(cx);
                        let workspace_mcp_enabled = this.workspace_mcp_enabled;
                        let allow_delegation = this.workspace_mcp_allow_delegation;
                        this.chat.update(cx, |chat, cx| {
                            chat.set_session_setup(
                                opts,
                                presets,
                                workspace_mcp_enabled,
                                allow_delegation,
                                false,
                                cx,
                            );
                        });
                        window.close_sheet(cx);
                    })),
            )
            .when(is_connected, |d| {
                d.child(
                    Button::new("setup-save-new-session")
                        .small()
                        .primary()
                        .cursor_pointer()
                        .label("Save & Start New Session")
                        .on_click(cx.listener(|this, _, window, cx| {
                            let (opts, presets) = this.build_options(cx);
                            let workspace_mcp_enabled = this.workspace_mcp_enabled;
                            let allow_delegation = this.workspace_mcp_allow_delegation;
                            this.chat.update(cx, |chat, cx| {
                                chat.set_session_setup(
                                    opts,
                                    presets,
                                    workspace_mcp_enabled,
                                    allow_delegation,
                                    true,
                                    cx,
                                );
                            });
                            window.close_sheet(cx);
                        })),
                )
            });

        div()
            .flex()
            .flex_col()
            .gap_2p5()
            .size_full()
            .child(tabs)
            .child(body)
            .child(Separator::horizontal())
            .child(footer)
    }
}

/// Open the ACP v2 Session Setup sheet (`additional_directories`, `system_prompt`, `mcp_servers`,
/// and the Official MCP Registry browser tab).
pub(crate) fn open_session_setup_sheet(
    chat: Entity<ChatAI>,
    initial: SessionSetupOptions,
    initial_presets: Vec<McpServerPreset>,
    initial_allow_delegation: bool,
    window: &mut Window,
    cx: &mut Context<ChatAI>,
) {
    let view = cx.new(|cx| {
        SessionSetupView::new(
            chat,
            initial,
            initial_presets,
            initial_allow_delegation,
            window,
            cx,
        )
    });
    window.open_sheet(cx, move |sheet, _window, _cx| {
        sheet
            .title("Session Context & MCP Servers")
            .size(px(580.))
            .child(view.clone())
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use mcp_registry::RemoteTransportKind;

    #[test]
    fn maps_resolved_registry_servers_to_stdio_acp_and_http_configs() {
        let stdio = ResolvedServer::Stdio {
            command: "npx".into(),
            args: vec!["-y".into(), "@example/mcp@1.0.0".into()],
            env: BTreeMap::from([("KEY".into(), "val".into())]),
        };
        assert_eq!(
            resolved_server_to_mcp_config("example".into(), stdio.clone(), false),
            McpServerConfig::Stdio {
                name: "example".into(),
                command: PathBuf::from("npx"),
                args: vec!["-y".into(), "@example/mcp@1.0.0".into()],
                env: BTreeMap::from([("KEY".into(), "val".into())]),
            }
        );
        assert_eq!(
            resolved_server_to_mcp_config("example".into(), stdio, true),
            McpServerConfig::Acp {
                name: "example".into(),
                command: PathBuf::from("npx"),
                args: vec!["-y".into(), "@example/mcp@1.0.0".into()],
                env: BTreeMap::from([("KEY".into(), "val".into())]),
            }
        );

        let http = ResolvedServer::Http {
            url: "https://mcp.example.com".into(),
            headers: BTreeMap::from([("Authorization".into(), "Bearer tok".into())]),
            transport: RemoteTransportKind::StreamableHttp,
        };
        assert_eq!(
            resolved_server_to_mcp_config("remote".into(), http, true),
            McpServerConfig::Http {
                name: "remote".into(),
                url: "https://mcp.example.com".into(),
                headers: BTreeMap::from([("Authorization".into(), "Bearer tok".into())]),
            }
        );
    }
}
