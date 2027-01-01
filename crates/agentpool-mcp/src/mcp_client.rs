//! An outbound MCP connection belongs to exactly one script or one tool lookup.
use agentpool_core::services::agent::McpServerConfig;
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rmcp::{
    ClientHandler, ErrorData, RoleClient, ServiceExt as _,
    model::*,
    service::{RequestContext, RunningService, ServiceError},
    transport::TokioChildProcess,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tokio::sync::{Notify, OnceCell, RwLock};

use crate::{mcp_servers, media};

struct Client(Option<PathBuf>);

// MCP still uses roots for clients that can supply a working directory.
#[allow(deprecated)]
impl ClientHandler for Client {
    fn get_info(&self) -> ClientConfig {
        let mut caps = ClientCapabilities::builder().enable_roots().build();
        // rmcp's default handlers decline both modes and reject sampling.
        caps.elicitation = Some(
            ElicitationCapability::new()
                .with_form(Default::default())
                .with_url(Default::default()),
        );
        ClientConfig::new(
            caps,
            Implementation::new("agentpool-mcp", env!("CARGO_PKG_VERSION")),
        )
    }

    async fn list_roots(
        &self,
        _: RequestContext<RoleClient>,
    ) -> Result<ListRootsResult, ErrorData> {
        let roots = self
            .0
            .as_ref()
            .and_then(|dir| url::Url::from_directory_path(dir).ok())
            .map(|uri| Root::new(uri.as_str()))
            .into_iter()
            .collect();
        Ok(ListRootsResult::new(roots))
    }
}

type Service = RunningService<RoleClient, Client>;

async fn connect(profiles: &Path, name: &str, cwd: Option<&Path>) -> Result<Service> {
    let profiles = profiles.to_owned();
    let server = name.to_owned();
    let config =
        tokio::task::spawn_blocking(move || mcp_servers::for_script(&profiles, &server)).await??;
    let client = Client(cwd.map(Path::to_owned));
    let service = match config {
        McpServerConfig::Stdio {
            command, args, env, ..
        } => {
            let mut cmd = tokio::process::Command::new(command);
            cmd.args(args).envs(env);
            if let Some(dir) = cwd {
                cmd.current_dir(dir);
            }
            let transport = TokioChildProcess::new(cmd).with_context(|| {
                format!("Cannot start MCP server `{name}`. Check its command and working folder.")
            })?;
            client.serve(transport).await
        }
        McpServerConfig::Http { url, headers, .. } => {
            use rmcp::transport::{
                StreamableHttpClientTransport,
                streamable_http_client::StreamableHttpClientTransportConfig,
            };
            let mut config =
                StreamableHttpClientTransportConfig::with_uri(url).reinit_on_expired_session(false);
            for (key, value) in headers {
                let header = key
                    .parse()
                    .with_context(|| format!("Invalid HTTP header name on MCP server `{name}`."))?;
                let value = value.parse().with_context(|| {
                    format!("Invalid value for header `{key}` on MCP server `{name}`.")
                })?;
                config.custom_headers.insert(header, value);
            }
            client
                .serve(StreamableHttpClientTransport::from_config(config))
                .await
        }
        McpServerConfig::Acp { .. } => unreachable!("checked by for_script"),
    };
    service.with_context(|| format!("Cannot initialize MCP server `{name}`. Check `mcp_servers`."))
}

fn describe(tool: &Tool) -> Value {
    json!({
        "name": tool.name,
        "description": tool.description.as_deref().unwrap_or_default(),
        "inputSchema": tool.input_schema,
    })
}

pub async fn lookup(
    profiles: PathBuf,
    name: String,
    cwd: Option<PathBuf>,
    tool: Option<String>,
    offset: Option<usize>,
) -> Result<String> {
    ensure!(
        cwd.as_ref().is_none_or(|p| p.is_absolute()),
        "Give an absolute path for `cwd`."
    );
    ensure!(
        tool.is_none() || offset.is_none(),
        "Leave out `offset` when asking for one `tool`."
    );
    let mut service = connect(&profiles, &name, cwd.as_deref()).await?;
    let tools = service.list_all_tools().await;
    service.close().await?;
    let tools = tools.with_context(|| format!("Cannot list tools of MCP server `{name}`."))?;
    if let Some(tool) = tool {
        let found = tools.iter().find(|it| it.name == tool).with_context(|| {
            format!("No tool `{tool}` on `{name}`. Leave out `tool` to list the names.")
        })?;
        return Ok(describe(found).to_string());
    }
    const PAGE: usize = 40;
    let offset = offset.unwrap_or_default();
    let page: Vec<_> = tools
        .iter()
        .skip(offset)
        .take(PAGE)
        .map(|it| {
            let mut description = it.description.as_deref().unwrap_or_default().to_owned();
            crate::mask::text(&mut description);
            let line = description.lines().next().unwrap_or_default();
            let mut brief: String = line.chars().take(140).collect();
            if brief.len() < description.len() {
                brief.push('…');
            }
            json!({"name":it.name,"description":brief})
        })
        .collect();
    let mut out = json!({"server":name,"tools":page});
    if offset.saturating_add(PAGE) < tools.len() {
        out["next"] = json!(offset + PAGE);
    }
    Ok(out.to_string())
}

/// One initialization even for concurrent mcp(name) calls. Keep a dead connection
/// until the script ends so a later call never silently starts another process.
#[derive(Default)]
pub struct Server {
    service: OnceCell<Result<RwLock<Service>, String>>,
    tools: OnceCell<Value>,
    stop_connecting: Notify,
}

impl Server {
    pub fn started(&self) -> bool {
        matches!(self.service.get(), Some(Ok(_)))
    }

    pub async fn close(&self) {
        // Cancel a pending handshake and prevent any waiting caller from starting a new one.
        self.stop_connecting.notify_one();
        let service = self
            .service
            .get_or_init(|| async { Err("The script is ending.".into()) })
            .await;
        if let Ok(service) = service {
            // Interrupt an in-flight call before waiting for its read guard.
            service.read().await.cancellation_token().cancel();
            let _ = service.write().await.close().await;
        }
    }

    pub async fn invoke(
        &self,
        profiles: &Path,
        cwd: Option<&Path>,
        name: &str,
        tool: Value,
        args: Value,
    ) -> Result<Value> {
        let service = self
            .service
            .get_or_init(|| async {
                tokio::select! {
                    _ = self.stop_connecting.notified() => Err("The script is ending.".into()),
                    service = connect(profiles, name, cwd) => {
                        service.map(RwLock::new).map_err(|e| format!("{e:#}"))
                    }
                }
            })
            .await
            .as_ref()
            .map_err(|message| anyhow!("{message}"))?
            .read()
            .await;
        let closed = || {
            anyhow!("MCP server `{name}` exited or disconnected. Start a new script to reconnect.")
        };
        if service.is_transport_closed() {
            return Err(closed());
        }
        let failed = |e: ServiceError| match e {
            ServiceError::TransportClosed | ServiceError::TransportSend(_) => closed().context(e),
            _ => anyhow!(e).context(format!("MCP server `{name}`")),
        };
        let Some(tool) = tool.as_str() else {
            let tools = self
                .tools
                .get_or_try_init(|| async {
                    let tools = service.list_all_tools().await.map_err(failed)?;
                    Ok::<Value, anyhow::Error>(tools.iter().map(describe).collect())
                })
                .await?;
            return Ok(tools.clone());
        };
        let Value::Object(args) = args else {
            bail!("Give `{tool}` an object of arguments.")
        };
        let call = CallToolRequestParams::new(tool.to_owned()).with_arguments(args);
        let answer = service.call_tool(call).await.map_err(failed)?;
        drop(service);
        result(answer)
            .await
            .with_context(|| format!("MCP tool `{name}.{tool}`"))
    }
}

async fn result(answer: CallToolResult) -> Result<Value> {
    let mut texts = Vec::new();
    let mut data = Vec::new();
    for block in answer.content {
        match block {
            ContentBlock::Text(t) => texts.push(t.text),
            ContentBlock::Image(i) => data.push(i.data),
            ContentBlock::Audio(a) => data.push(a.data),
            ContentBlock::ResourceLink(link) => texts.push(link.uri),
            ContentBlock::Resource(resource) => match resource.resource {
                ResourceContents::TextResourceContents { text, .. } => texts.push(text),
                ResourceContents::BlobResourceContents { blob, .. } => data.push(blob),
                _ => continue,
            },
            _ => continue,
        }
    }
    if answer.is_error == Some(true) {
        if texts.is_empty() {
            bail!("The tool reported an error without a message.")
        }
        bail!("{}", texts.join("\n"));
    }
    let value = answer.structured_content.unwrap_or_else(|| {
        if texts.is_empty() {
            return Value::Null;
        }
        let mut text = texts.join("\n");
        crate::mask::text(&mut text);
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    });
    if data.is_empty() {
        return Ok(value);
    }
    let files = data
        .into_iter()
        .map(|s| Ok((STANDARD.decode(s)?.into(), None)))
        .collect::<Result<_>>()?;
    let saved = media::save(files).await;
    let media: Vec<_> = saved.iter().map(media::Medium::describe).collect();
    Ok(json!({"value":value,"media":media}))
}
