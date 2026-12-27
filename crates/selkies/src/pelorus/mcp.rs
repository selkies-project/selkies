/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The session's tools over the [Model Context Protocol](https://modelcontextprotocol.io), for an
//! agent that brings its own model: `/api/pelorus/mcp` ([`ROUTE`]), the protocol's Streamable HTTP
//! transport.
//!
//! It is one more way in to [`tools::call`], with the descriptions the chat's model is given and
//! the same rules: nothing is carried out here. Under `--pelorus-mcp` alone is it served, and it
//! takes one credential, an agent's own ([`super::credentials`]), which says whether the agent may
//! act or only look; one that may only look is offered no tool that acts. The gate checks the
//! `Origin` and then the credential on every request, and a call ends as its credential is revoked
//! or its client goes away.
//!
//! No state is kept between requests, as the current revision of the protocol has it; a client of
//! an earlier one is answered its `initialize` and served the same way, without a session. Whether
//! an agent is given pictures of the screen, which show more than the text does, is its
//! credential's to say as well; its address can go without them (`?screenshots=0`), and cannot ask
//! for them where the credential has none.

use std::sync::Arc;

use ::pelorus::tools::{Capabilities, Definition, Effect, definitions, system_prompt};
use axum::body::Body;
use axum::extract::{Extension, Request};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
    Tool, ToolAnnotations,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde_json::{Map, Value as Json, json};
use tokio::sync::Semaphore;

use super::credentials::{self, Granted};
use super::presence::Agent;
use super::tools;
use crate::http::routes::json_error;

/// The route, under [`super::API_PREFIX`].
pub const ROUTE: &str = "/mcp";

/// The most a request's body may hold; a text to type is the longest thing in one.
const MAX_BODY: usize = 1024 * 1024;

/// Requests running or waiting their turn; more are answered 503.
const MAX_PENDING: usize = 16;

static PENDING: Semaphore = Semaphore::const_new(MAX_PENDING);

/// One request's view of the session: who asks, and what the session offers them.
struct Session {
    granted: Granted,
    capabilities: Capabilities,
}

/// A tool as the protocol describes one.
fn described(tool: Definition) -> Tool {
    let schema = match tool.parameters {
        Json::Object(schema) => schema,
        _ => Map::new(),
    };
    Tool::new(tool.name, tool.description, schema).with_annotations(
        ToolAnnotations::new()
            .read_only(tool.effect == Effect::Reads)
            .destructive(tool.effect == Effect::Changes),
    )
}

/// What a tool returned as the protocol carries it.
fn answered(output: tools::Output) -> CallToolResult {
    let mut content = vec![ContentBlock::text(output.text)];
    if let Some(png) = output.image {
        let png = base64::engine::general_purpose::STANDARD.encode(png);
        content.push(ContentBlock::image(png, "image/png"));
    }
    if output.failed {
        CallToolResult::error(content)
    } else {
        CallToolResult::success(content)
    }
}

impl ServerHandler for Session {
    fn get_info(&self) -> ServerConfig {
        let date = jiff::ZonedDateTime::now()
            .strftime("%A, %B %-d, %Y")
            .to_string();
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new("selkies", env!("CARGO_PKG_VERSION"))
                    .with_title("Selkies desktop"),
            )
            .with_instructions(system_prompt(self.capabilities, &date))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = definitions(self.capabilities);
        // Which tools there are follows the credential and what runs in the session.
        Ok(
            ListToolsResult::with_all_items(tools.into_iter().map(described).collect())
                .with_ttl_ms(0)
                .with_cache_scope(CacheScope::Private),
        )
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let name = request.name.as_ref();
        if !definitions(self.capabilities)
            .iter()
            .any(|t| t.name == name)
        {
            return Err(ErrorData::invalid_params(
                format!("There is no tool named `{name}` for this agent in this session."),
                None,
            ));
        }
        credentials::used(&self.granted);
        let args = Json::Object(request.arguments.unwrap_or_default());
        let mut fields = Map::new();
        fields.insert("agent".into(), json!(self.granted.id));
        fields.insert("tool".into(), json!(name));
        crate::http::audit::emit("agent.call", fields);
        let agent = Agent::outside(&self.granted.id, &self.granted.name);
        let output = tokio::select! {
            output = tools::call(name, &args, self.capabilities, &agent) => output,
            () = credentials::revoked(&self.granted) => {
                tools::Output::fail("The user revoked this agent's credential.")
            }
            () = context.ct.cancelled() => tools::Output::fail("The call was cancelled."),
        };
        Ok(CallToolResponse::Complete(answered(output)))
    }
}

/// Whether a request's address goes without pictures.
fn declines_screenshots(query: Option<&str>) -> bool {
    url::form_urlencoded::parse(query.unwrap_or("").as_bytes())
        .any(|(name, value)| name == "screenshots" && matches!(&*value, "0" | "false"))
}

/// `POST /api/pelorus/mcp`: one message of the protocol; any other method is answered 405.
pub async fn handle(Extension(granted): Extension<Granted>, request: Request) -> Response {
    let Ok(_place) = PENDING.try_acquire() else {
        return json_error(StatusCode::SERVICE_UNAVAILABLE, "too many requests at once");
    };
    let sees = granted.sees && !declines_screenshots(request.uri().query());
    let capabilities = Capabilities {
        looking: !granted.acts,
        ..tools::capabilities(sees).await
    };
    let session = move || {
        Ok(Session {
            granted: granted.clone(),
            capabilities,
        })
    };
    // The gate has held the `Origin` to the server's own rule, and a name rebound to this host
    // brings no credential with it.
    let config = StreamableHttpServerConfig::default()
        .disable_allowed_hosts()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(MAX_BODY);
    let service =
        StreamableHttpService::new(session, Arc::new(NeverSessionManager::default()), config);
    service.handle(request).await.map(Body::new).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all() -> Capabilities {
        Capabilities {
            shell: true,
            vision: true,
            windows: true,
            apps: true,
            looking: false,
        }
    }

    #[test]
    fn a_tool_says_whether_it_changes_anything() {
        let hints = |name: &str| {
            let tool = definitions(all()).into_iter().find(|t| t.name == name);
            let tool = serde_json::to_value(described(tool.unwrap())).unwrap();
            assert_eq!(tool["inputSchema"]["type"], "object", "{name}");
            let hints = &tool["annotations"];
            (
                hints["readOnlyHint"].as_bool().unwrap(),
                hints["destructiveHint"].as_bool().unwrap(),
            )
        };
        assert_eq!(hints("screenshot"), (true, false));
        assert_eq!(hints("wait"), (true, false));
        assert_eq!(hints("look"), (false, false), "it raises the window");
        assert_eq!(hints("scroll"), (false, false));
        assert_eq!(hints("click"), (false, true));
        assert_eq!(hints("shell"), (false, true));
    }

    #[test]
    fn a_picture_is_image_content_beside_its_text() {
        let output = tools::Output {
            text: "The screen.".into(),
            image: Some(vec![1, 2, 3]),
            failed: false,
        };
        let result = serde_json::to_value(answered(output)).unwrap();
        assert_eq!(result["isError"], false);
        assert_eq!(result["content"][0]["text"], "The screen.");
        assert_eq!(result["content"][1]["type"], "image");
        assert_eq!(result["content"][1]["data"], "AQID");
        assert_eq!(result["content"][1]["mimeType"], "image/png");
        let failed = answered(tools::Output::fail("no"));
        assert_eq!(serde_json::to_value(failed).unwrap()["isError"], true);
    }

    #[test]
    fn an_address_can_go_without_pictures() {
        assert!(declines_screenshots(Some("screenshots=0")));
        assert!(declines_screenshots(Some("a=b&screenshots=false")));
        assert!(!declines_screenshots(Some("screenshots=1")));
        assert!(!declines_screenshots(None));
    }
}
