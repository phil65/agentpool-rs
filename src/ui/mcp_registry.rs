//! The MCP Registry tab of the Session Context dialog: search the Official MCP Registry, see
//! what each server is (title, version, how it runs, what it needs), and add it as a preset,
//! configuring required env vars / headers / arguments inline first.

use mcp_registry::{
    ConfigField, ServerOption, ServerResponse, collect_option_fields, preferred_option,
};
use rune::{Cursor, El, ScrollSpec, Tx, col, el, icon, row, spacer, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, Spinner, Switch, TextInput};
use rune_theme_opencode::icons;

use crate::state::{AppState, find_registry_preset};

pub fn render_registry_tab(s: &AppState, k: &Kit) -> El {
    let modal = &s.setup_modal;
    let query = modal.registry_search.text.trim().to_string();

    let toolbar = row()
        .key("mcp-reg-toolbar")
        .w_full()
        .gap(8.0)
        .center_y()
        .child(
            el().grow(1.0).min_w(0.0).child(
                TextInput::new(&modal.registry_search)
                    .width(None)
                    .placeholder("Search the Official MCP Registry (filesystem, github, postgres…)")
                    .on_edit(|app: &mut AppState| &mut app.setup_modal.registry_search)
                    .on_submit(|app: &mut AppState, _| app.fetch_mcp_registry(false))
                    .build(k),
            ),
        )
        .child(
            Button::new("Search")
                .variant(ButtonVariant::Contrast)
                .control_size(ControlSize::Regular)
                .icon(&icons::MAGNIFYING_GLASS)
                .on_press(|app: &mut AppState| app.fetch_mcp_registry(false))
                .build(k),
        );

    let shown: Vec<&ServerResponse> = s
        .mcp_registry_cache
        .iter()
        .filter(|entry| entry.server.matches_query(&query))
        .collect();

    let mut status = row().key("mcp-reg-status").w_full().gap(6.0).center_y();
    if modal.registry_loading {
        status = status.child(Spinner::new().size(12.0).build(k)).child(
            text("Querying the registry…")
                .font(k.ty.small)
                .color(k.c.text_muted),
        );
    } else if let Some(err) = &modal.registry_error {
        status = status.child(text(err.clone()).font(k.ty.small).color(k.c.danger.fg));
    } else {
        let more = if s.mcp_registry_next_cursor.is_some() {
            "+"
        } else {
            ""
        };
        status = status.child(
            text(if query.is_empty() {
                format!("{}{more} servers", shown.len())
            } else {
                format!("{}{more} servers matching “{query}”", shown.len())
            })
            .font(k.ty.small)
            .color(k.c.text_faint),
        );
    }

    let mut list = col().key("mcp-reg-list").w_full().gap(2.0);
    if shown.is_empty() && !modal.registry_loading {
        list = list.child(
            text("No servers found. Press Enter to search the registry.")
                .font(k.ty.small)
                .color(k.c.text_muted),
        );
    }
    for (ix, entry) in shown.iter().enumerate() {
        list = list.child(server_row(s, k, ix, entry));
    }
    if s.mcp_registry_next_cursor.is_some() && !modal.registry_loading {
        list = list.child(
            el().key("mcp-reg-more").pt(6.0).child(
                Button::new("Load more")
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Regular)
                    .on_press(|app: &mut AppState| app.fetch_mcp_registry(true))
                    .build(k),
            ),
        );
    }

    col()
        .key("mcp-reg-body")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .gap(8.0)
        .child(toolbar)
        .child(status)
        .child(
            col()
                .key("mcp-reg-scroll")
                .w_full()
                .grow(1.0)
                .shrink()
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(list),
        )
}

/// One registry server: title, version and how it runs on the first line, its reverse-DNS
/// name and launch target on the second, the description below; Add / Configure on the right.
fn server_row(s: &AppState, k: &Kit, ix: usize, entry: &ServerResponse) -> El {
    let server = &entry.server;
    let option = preferred_option(server);
    let presets = &s.settings_store.settings().mcp_server_presets;
    let added = find_registry_preset(presets, server).is_some();
    let required = option
        .map(|o| {
            collect_option_fields(o)
                .into_iter()
                .filter(|f| f.is_required && f.default.is_none())
                .count()
        })
        .unwrap_or(0);
    let missing_runtime = option
        .and_then(|o| o.required_runtime().map(str::to_string))
        .filter(|rt| s.setup_modal.runtime_available.get(rt) == Some(&false));
    let drafting = s
        .setup_modal
        .registry_draft
        .as_ref()
        .is_some_and(|d| d.server.name == server.name);

    let mut title = row().gap(8.0).center_y().flex_wrap().child(
        text(server.display_title().to_string())
            .font(k.ty.small_medium)
            .color(k.c.text_base),
    );
    if !server.version.is_empty() {
        title = title.child(
            text(format!("v{}", server.version))
                .font(k.ty.small)
                .color(k.c.text_faint),
        );
    }
    for badge in server.transport_badges() {
        title = title.child(tag(k, badge, k.c.text_muted));
    }
    if let Some(rt) = &missing_runtime {
        title = title.child(tag(k, format!("needs {rt}"), k.c.warning.fg));
    }
    if required > 0 {
        title = title.child(tag(k, format!("{required} required"), k.c.text_muted));
    }
    if added {
        title = title.child(tag(k, "added".to_string(), k.c.success.fg));
    }
    if entry.official_meta().is_some() && !entry.is_active() {
        title = title.child(tag(k, "deprecated".to_string(), k.c.danger.fg));
    }

    let mut id_line = row().gap(8.0).center_y().min_w(0.0).child(
        text(server.name.clone())
            .font(k.ty.small)
            .color(k.c.text_faint),
    );
    if let Some(target) = option.map(launch_target) {
        id_line = id_line.child(
            el().min_w(0.0).shrink().child(
                text(target)
                    .font(rune::TextStyle {
                        size: k.ty.small.size,
                        line_height: k.ty.small.line_height,
                        ..k.ty.mono
                    })
                    .color(k.c.text_muted)
                    .truncate(),
            ),
        );
    }

    let mut info = col()
        .min_w(0.0)
        .grow(1.0)
        .shrink()
        .gap(3.0)
        .child(title)
        .child(id_line);
    if !server.description.trim().is_empty() {
        info = info.child(
            text(server.description.clone())
                .font(k.ty.small)
                .color(k.c.text_muted)
                .max_lines(2),
        );
    }

    // Fixed width, right-aligned: link icons and buttons line up from row to row.
    let mut actions = row().w(150.0).gap(4.0).center_y().child(spacer());
    if let Some(url) = server.primary_url().map(str::to_string) {
        actions = actions.child(
            el().key(format!("mcp-srv-link-{ix}"))
                .padding(6.0)
                .radius(k.radius.sm)
                .cursor(Cursor::Pointer)
                .hover_fill(k.c.hover)
                .help(url.clone())
                .child(icon(&icons::SQUARE_ARROW_TOP_RIGHT, 14.0).color(k.c.icon_muted))
                .on_press(move |_: &mut AppState, tx: &mut Tx| {
                    let _ = tx.open_url_then(&url, |_: &mut AppState, _, _| {});
                }),
        );
    }
    let label = if required > 0 {
        "Configure"
    } else if added {
        "Update"
    } else {
        "Add"
    };
    let server_for_add = server.clone();
    actions = actions.child(
        Button::new(label)
            .variant(if added || required > 0 {
                ButtonVariant::Outline
            } else {
                ButtonVariant::Contrast
            })
            .control_size(ControlSize::Regular)
            .disabled(option.is_none() || drafting)
            .on_press(move |app: &mut AppState| {
                app.begin_add_registry_server(server_for_add.clone())
            })
            .build(k),
    );

    let mut out = col()
        .key(format!("mcp-srv-{ix}"))
        .w_full()
        .gap(8.0)
        .px(10.0)
        .py(8.0)
        .radius(k.radius.md)
        .hover_fill(k.c.hover)
        .child(row().w_full().gap(12.0).child(info).child(actions));
    if drafting {
        out = out.fill(k.c.layer_01).child(config_form(s, k));
    }
    out
}

/// The inline form for a server that needs values before it can be added.
fn config_form(s: &AppState, k: &Kit) -> El {
    let Some(draft) = &s.setup_modal.registry_draft else {
        return col();
    };
    let mut form = col().key("mcp-reg-config").w_full().gap(10.0).pl(2.0);
    for (fix, (field, edit)) in draft.fields.iter().enumerate() {
        form = form.child(field_input(k, fix, field, edit));
    }
    if matches!(
        preferred_option(&draft.server),
        Some(ServerOption::Package(_))
    ) && s.can_mcp_over_acp()
    {
        form = form.child(
            Switch::new(draft.use_acp_tunnel)
                .label("Run through the ACP connection (MCP-over-ACP) instead of by the agent")
                .on_toggle(|app: &mut AppState| {
                    if let Some(d) = app.setup_modal.registry_draft.as_mut() {
                        d.use_acp_tunnel = !d.use_acp_tunnel;
                    }
                })
                .build(k),
        );
    }
    if let Some(err) = &draft.error {
        form = form.child(text(err.clone()).font(k.ty.small).color(k.c.danger.fg));
    }
    form.child(
        row()
            .w_full()
            .gap(6.0)
            .child(spacer())
            .child(
                Button::new("Cancel")
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Regular)
                    .on_press(|app: &mut AppState| app.setup_modal.registry_draft = None)
                    .build(k),
            )
            .child(
                Button::new("Add server")
                    .variant(ButtonVariant::Contrast)
                    .control_size(ControlSize::Regular)
                    .icon(&icons::PLUS)
                    .on_press(|app: &mut AppState| app.confirm_registry_draft())
                    .build(k),
            ),
    )
}

fn field_input(k: &Kit, fix: usize, field: &ConfigField, edit: &rune::TextEdit) -> El {
    let mut head = row().gap(8.0).center_y().child(
        text(field.label.clone())
            .font(k.ty.small_medium)
            .color(k.c.text_base),
    );
    if field.is_required {
        head = head.child(tag(k, "required".to_string(), k.c.warning.fg));
    }
    if field.is_secret {
        head = head.child(tag(k, "secret".to_string(), k.c.text_muted));
    }
    let placeholder = field
        .placeholder
        .clone()
        .or_else(|| field.default.clone())
        .unwrap_or_else(|| {
            if field.is_secret {
                "Secret value".to_string()
            } else {
                format!("Enter {}", field.label)
            }
        });
    let mut input = TextInput::new(edit)
        .width(None)
        .placeholder(placeholder)
        .on_edit(move |app: &mut AppState| {
            &mut app
                .setup_modal
                .registry_draft
                .as_mut()
                .expect("draft open while its form is drawn")
                .fields[fix]
                .1
        });
    if field.is_secret {
        input = input.secure();
    }
    let mut out = col()
        .key(format!("mcp-reg-field-{fix}"))
        .w_full()
        .gap(4.0)
        .child(head);
    if let Some(desc) = field.description.as_ref().filter(|d| !d.trim().is_empty()) {
        out = out.child(text(desc.clone()).font(k.ty.small).color(k.c.text_muted));
    }
    out.child(input.build(k))
}

/// What runs: `npx @scope/pkg@1.2.3`, `uvx pkg==1.0`, `docker image:tag`, or the remote URL.
fn launch_target(option: ServerOption<'_>) -> String {
    match option {
        ServerOption::Package(pkg) => {
            let runner = option
                .required_runtime()
                .unwrap_or(pkg.registry_type.as_str());
            match pkg.version.as_deref().filter(|v| !v.is_empty()) {
                Some(v) => format!("{runner} {}@{v}", pkg.identifier),
                None => format!("{runner} {}", pkg.identifier),
            }
        }
        ServerOption::Remote(remote) => remote.url.clone(),
    }
}

/// A small outlined text tag in `color`.
fn tag(k: &Kit, label: String, color: rune::Color) -> El {
    el().px(6.0)
        .radius(k.radius.sm)
        .border(1.0, k.c.border_muted)
        .child(text(label).font(k.ty.small).color(color))
}

#[cfg(test)]
mod tests {
    use agentpool_core::services::agent::McpServerConfig;
    use rune::{Env, Runtime};

    use crate::{
        demo,
        state::{AppState, find_registry_preset},
        ui,
    };

    fn runtime(scene: fn(&mut AppState)) -> Runtime<AppState> {
        let mut s = AppState::init();
        scene(&mut s);
        let mut rt = Runtime::new(s, ui::view, (1100.0, 800.0), Env::new(true, 1.0));
        for _ in 0..30 {
            rt.frame(1.0 / 30.0);
        }
        rt
    }

    fn preset<'a>(s: &'a AppState, name: &str) -> Option<&'a McpServerConfig> {
        s.settings_store
            .settings()
            .mcp_server_presets
            .iter()
            .find(|p| p.name() == name)
            .map(|p| &p.server)
    }

    /// A preset as sent with `session/*`: its secrets read back from the (test) keyring.
    fn resolved(s: &AppState, name: &str) -> Option<McpServerConfig> {
        s.settings_store
            .settings()
            .enabled_mcp_servers_with(&*agentpool_core::secrets::store())
            .into_iter()
            .find(|server| server.name() == name)
    }

    /// The preset's `secret_keys`, and the JSON written to settings.json for it.
    fn stored(s: &AppState, name: &str) -> (Vec<String>, String) {
        let preset = s
            .settings_store
            .settings()
            .mcp_server_presets
            .iter()
            .find(|p| p.name() == name)
            .expect("preset added");
        (
            preset.secret_keys.clone(),
            serde_json::to_string(preset).expect("preset serializes"),
        )
    }

    #[test]
    fn rows_show_launch_target_and_list_stays_inside_the_dialog() {
        let mut rt = runtime(demo::scene_mcp_registry);
        assert!(rt.presented("mcp-srv-3").is_some());
        // A real page: far more rows than fit.
        rt.update(|s, _| {
            let page = s.mcp_registry_cache.clone();
            for _ in 0..10 {
                s.mcp_registry_cache.extend(page.iter().cloned());
            }
        });
        for _ in 0..30 {
            rt.frame(1.0 / 30.0);
        }
        // The dialog's own body element (rune-kit keys it `body`).
        let ([_, dy, _, dh], _) = rt.presented("body").expect("dialog body drawn");
        let last = format!("mcp-srv-{}", rt.state.mcp_registry_cache.len() - 1);
        rt.update({
            let last = last.clone();
            move |_, tx| tx.scroll_into_view(last)
        });
        for _ in 0..30 {
            rt.frame(1.0 / 30.0);
        }
        let ([_, ry, _, rh], _) = rt.presented(&last).expect("last row drawn");
        assert!(
            ry >= dy - 0.5 && ry + rh <= dy + dh + 0.5,
            "last row [{ry}, {rh}] is not reachable inside the dialog body [{dy}, {dh}]"
        );
    }

    #[test]
    fn servers_without_required_values_are_added_directly() {
        let mut s = AppState::init();
        demo::scene_mcp_registry(&mut s);
        let server = s.mcp_registry_cache[3].server.clone();
        s.begin_add_registry_server(server);
        assert!(s.setup_modal.registry_draft.is_none());
        match preset(&s, "old-weather") {
            Some(
                McpServerConfig::Stdio { command, args, .. }
                | McpServerConfig::Acp { command, args, .. },
            ) => {
                assert_eq!(command.to_str(), Some("npx"));
                assert!(
                    args.iter().any(|a| a.contains("old-weather-mcp")),
                    "{args:?}"
                );
            }
            other => panic!("expected a stdio preset, got {other:?}"),
        }
    }

    #[test]
    fn required_values_open_a_draft_and_resolve_into_the_preset() {
        let mut s = AppState::init();
        demo::scene_mcp_registry_configure(&mut s);
        assert!(preset(&s, "postgres").is_none());
        // Missing required value: stays open with an error.
        s.confirm_registry_draft();
        let draft = s
            .setup_modal
            .registry_draft
            .as_ref()
            .expect("draft still open");
        assert!(draft.error.is_some());

        let draft = s.setup_modal.registry_draft.as_mut().unwrap();
        draft.fields[0].1 = rune::TextEdit::new("postgresql://me@localhost/db");
        s.confirm_registry_draft();
        assert!(s.setup_modal.registry_draft.is_none());
        let (secret_keys, json) = stored(&s, "postgres");
        assert_eq!(secret_keys, vec!["DATABASE_URL"]);
        assert!(!json.contains("postgresql://"), "{json}");
        let env = match resolved(&s, "postgres") {
            Some(
                McpServerConfig::Stdio { command, env, .. }
                | McpServerConfig::Acp { command, env, .. },
            ) => {
                assert_eq!(command.to_str(), Some("uvx"));
                env
            }
            other => panic!("expected a stdio preset, got {other:?}"),
        };
        assert_eq!(
            env.get("DATABASE_URL").map(String::as_str),
            Some("postgresql://me@localhost/db")
        );
    }

    #[test]
    fn remote_servers_put_required_headers_on_the_http_preset() {
        let mut s = AppState::init();
        demo::scene_mcp_registry(&mut s);
        let server = s.mcp_registry_cache[2].server.clone();
        s.begin_add_registry_server(server);
        let draft = s
            .setup_modal
            .registry_draft
            .as_mut()
            .expect("needs the API key");
        draft.fields[0].1 = rune::TextEdit::new("Bearer abc");
        s.confirm_registry_draft();
        let (secret_keys, json) = stored(&s, "web-search");
        assert_eq!(secret_keys, vec!["Authorization"]);
        assert!(!json.contains("Bearer abc"), "{json}");
        match resolved(&s, "web-search") {
            Some(McpServerConfig::Http { url, headers, .. }) => {
                assert_eq!(url, "https://mcp.search.example.com/mcp");
                assert_eq!(
                    headers.get("Authorization").map(String::as_str),
                    Some("Bearer abc")
                );
            }
            other => panic!("expected an HTTP preset, got {other:?}"),
        }
    }

    fn registry_server(name: &str, url: &str) -> mcp_registry::ServerDetail {
        serde_json::from_value(serde_json::json!({
            "name": name, "description": "", "version": "1.0.0",
            "remotes": [{"type": "streamable-http", "url": url, "headers": [
                {"name": "Authorization", "isRequired": true, "isSecret": true}
            ]}]
        }))
        .unwrap()
    }

    fn add(s: &mut AppState, server: &mcp_registry::ServerDetail, key: &str) {
        s.begin_add_registry_server(server.clone());
        let draft = s.setup_modal.registry_draft.as_mut().expect("needs a key");
        draft.fields[0].1 = rune::TextEdit::new(key);
        s.confirm_registry_draft();
    }

    fn key_of(s: &AppState, name: &str) -> Option<String> {
        match resolved(s, name)? {
            McpServerConfig::Http { headers, .. } => headers.get("Authorization").cloned(),
            _ => None,
        }
    }

    #[test]
    fn servers_with_the_same_short_name_are_kept_apart() {
        let mut s = AppState::init();
        s.settings_store.settings_mut().mcp_server_presets.clear();
        let first = registry_server("com.first-vendor/mcp", "https://mcp.first.example/mcp");
        let second = registry_server("com.second-vendor/mcp", "https://mcp.second.example/mcp");
        add(&mut s, &first, "key-1");
        let presets = &s.settings_store.settings().mcp_server_presets;
        assert!(find_registry_preset(presets, &first).is_some());
        assert!(find_registry_preset(presets, &second).is_none());

        add(&mut s, &second, "key-2");
        assert_eq!(key_of(&s, "mcp").as_deref(), Some("key-1"));
        assert_eq!(key_of(&s, "second-vendor-mcp").as_deref(), Some("key-2"));

        // Adding a server again replaces its own preset.
        add(&mut s, &second, "key-3");
        assert_eq!(key_of(&s, "second-vendor-mcp").as_deref(), Some("key-3"));
        assert_eq!(s.settings_store.settings().mcp_server_presets.len(), 2);
    }

    #[test]
    fn presets_saved_without_a_registry_name_are_recognised_by_their_target() {
        let mut s = AppState::init();
        demo::scene_mcp_registry(&mut s);
        let server = s.mcp_registry_cache[3].server.clone();
        s.begin_add_registry_server(server.clone());
        let count = s.settings_store.settings().mcp_server_presets.len();
        for preset in &mut s.settings_store.settings_mut().mcp_server_presets {
            preset.registry_name = None;
        }
        // The next version of the same server replaces it.
        let mut update = server.clone();
        update.packages[0].version = Some("99.0.0".into());
        s.begin_add_registry_server(update);
        assert_eq!(s.settings_store.settings().mcp_server_presets.len(), count);

        // Another server with the short name does not.
        for preset in &mut s.settings_store.settings_mut().mcp_server_presets {
            preset.registry_name = None;
        }
        let mut other = server;
        other.name = "com.other/old-weather".into();
        other.packages[0].identifier = "other-weather".into();
        s.begin_add_registry_server(other);
        assert_eq!(
            s.settings_store.settings().mcp_server_presets.len(),
            count + 1
        );
        assert!(preset(&s, "other-old-weather").is_some());
    }
}
