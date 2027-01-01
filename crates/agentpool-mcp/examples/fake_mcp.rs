//! A stdio server for the script tests. Its file stays locked until the process exits.
use std::fs::File;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use rmcp::{
    ErrorData, ServerHandler, ServiceExt as _,
    model::*,
    service::{RequestContext, RoleServer},
};
use serde_json::json;

struct Server(AtomicUsize);

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let schema = json!({"type":"object","properties":{"label":{"type":"string"}}});
        let mut tools: Vec<_> = [
            "info",
            "plain",
            "json",
            "take_picture",
            "fail",
            "wait",
            "exit",
            "questions",
            "then",
        ]
        .into_iter()
        .map(|name| {
            Tool::new(
                name,
                format!("Test {name}.\nAnother line."),
                schema.as_object().unwrap().clone(),
            )
        })
        .collect();
        for n in 0..34 {
            tools.push(Tool::new(format!("extra_{n}"), "Unused", JsonObject::new()));
        }
        Ok(ListToolsResult::with_all_items(tools))
    }

    #[allow(deprecated)]
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let token = std::env::var("EXAMPLE_TOKEN").unwrap_or_default();
        let text = |s: &str| CallToolResult::success(vec![ContentBlock::text(s.to_owned())]);
        let result = match request.name.as_ref() {
            "info" => {
                let mut reply = text("ignored");
                reply.structured_content = Some(json!({
                    "pid":std::process::id(), "count":self.0.fetch_add(1,Ordering::Relaxed)+1,
                    "cwd":std::env::current_dir().unwrap(),"key":format!("got {token} here"),
                    "length":token.len(),"args":request.arguments,
                }));
                reply
            }
            "plain" | "then" => text("plain text"),
            "json" => text(r#"{"parsed":42}"#),
            "take_picture" => CallToolResult::success(vec![
                ContentBlock::text("done"),
                ContentBlock::image("iVBORw0KGgo=", "image/png"),
                ContentBlock::audio("UklGRjEyMzRXQVZF", "audio/wav"),
            ]),
            "fail" => {
                CallToolResult::error(vec![ContentBlock::text(format!("Bad label with {token}"))])
            }
            "exit" => std::process::exit(0),
            "wait" => std::future::pending().await,
            "questions" => {
                let peer = &context.peer;
                let roots = peer.list_roots().await.unwrap();
                let form = serde_json::from_value(json!({
                    "mode":"form","message":"OK?",
                    "requestedSchema":{"type":"object","properties":{}}
                }))
                .unwrap();
                let form = peer.create_elicitation(form).await.unwrap();
                let sample = serde_json::from_value(json!({
                    "messages":[{"role":"user","content":{"type":"text","text":"Hello"}}],
                    "maxTokens":5
                }))
                .unwrap();
                let declined = peer.create_message(sample).await.is_err();
                CallToolResult::structured(
                    json!({"roots":roots.roots,"answer":form.action,"declined":declined}),
                )
            }
            _ => return Err(ErrorData::invalid_params("unknown tool", None)),
        };
        Ok(result.into())
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let folder = PathBuf::from(std::env::args_os().nth(1).unwrap());
    let file = File::create(folder.join(std::process::id().to_string()))?;
    file.lock()?;
    if let Some(marker) = std::env::args_os().nth(2) {
        File::create(marker)?;
        std::future::pending::<()>().await;
    }
    Server(AtomicUsize::new(0))
        .serve(rmcp::transport::stdio())
        .await?
        .waiting()
        .await?;
    Ok(())
}
