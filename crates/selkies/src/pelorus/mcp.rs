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

use std::collections::BTreeMap;
use std::error::Error as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ::pelorus::tools::{Capabilities, Definition, Effect, definitions, system_prompt};
use axum::body::{Body, to_bytes};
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

use super::credentials::{self, Granted};
use super::presence::Agent;
use super::tools;
use crate::http::routes::json_error;

/// The route, under [`super::API_PREFIX`].
pub const ROUTE: &str = "/mcp";

/// The most a request's body may hold; a text to type is the longest thing in one.
const MAX_BODY: usize = 1024 * 1024;

/// How long a request's body may take to arrive.
const BODY_TIME: Duration = Duration::from_secs(60);

/// Requests running or waiting their turn, of all agents and of any one, which therefore keeps no
/// other out; more are answered 503.
const MOST_AT_ONCE: usize = 32;
const MOST_OF_ONE: usize = 8;

/// The agents whose requests those are, one entry for each.
static AT_ONCE: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// One request's place among them.
struct Place {
    among: &'static Mutex<Vec<String>>,
    agent: String,
}

impl Place {
    fn take(among: &'static Mutex<Vec<String>>, agent: &str) -> Option<Place> {
        let mut taken = among.lock().unwrap_or_else(PoisonError::into_inner);
        let own = taken.iter().filter(|id| *id == agent).count();
        (taken.len() < MOST_AT_ONCE && own < MOST_OF_ONE).then(|| {
            taken.push(agent.to_string());
            Place {
                among,
                agent: agent.to_string(),
            }
        })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut taken = self.among.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(at) = taken.iter().position(|id| *id == self.agent) {
            taken.swap_remove(at);
        }
    }
}

/// How many requests a second an agent has, and how many seconds' worth at once after it was still;
/// more are answered 429. A model makes a few a second, and each is an event of the audit trail.
const EACH_SECOND: u32 = 20;
const SAVED_UP: Duration = Duration::from_secs(2);

/// Until when each agent's requests are spent at that pace; one that is past is as good as none.
static SPENT: Mutex<BTreeMap<String, Instant>> = Mutex::new(BTreeMap::new());

/// Whether `agent` may make a request at `now`, which is then counted.
fn in_pace(spent: &Mutex<BTreeMap<String, Instant>>, agent: &str, now: Instant) -> bool {
    let mut spent = spent.lock().unwrap_or_else(PoisonError::into_inner);
    spent.retain(|_, until| *until > now);
    let until = spent.get(agent).copied().unwrap_or(now);
    let fits = until < now + SAVED_UP;
    if fits {
        spent.insert(
            agent.to_string(),
            until + Duration::from_secs(1) / EACH_SECOND,
        );
    }
    fits
}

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
    if !in_pace(&SPENT, &granted.id, Instant::now()) {
        return json_error(StatusCode::TOO_MANY_REQUESTS, "too many requests a second");
    }
    let Some(_place) = Place::take(&AT_ONCE, &granted.id) else {
        return json_error(StatusCode::SERVICE_UNAVAILABLE, "too many requests at once");
    };
    // A body that does not come would keep the place, past the credential's end as well.
    let (parts, body) = request.into_parts();
    let body = tokio::select! {
        body = to_bytes(body, MAX_BODY) => body,
        () = credentials::revoked(&granted) => return credentials::unauthorized(),
        () = tokio::time::sleep(BODY_TIME) => {
            return json_error(StatusCode::REQUEST_TIMEOUT, "the body did not arrive");
        }
    };
    let body = match body {
        Ok(body) => body,
        Err(e)
            if e.source()
                .is_some_and(|e| e.is::<http_body_util::LengthLimitError>()) =>
        {
            return json_error(StatusCode::PAYLOAD_TOO_LARGE, "the body is too long");
        }
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "the body broke off"),
    };
    let request = Request::from_parts(parts, Body::from(body));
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
    fn an_agent_calls_no_faster_than_a_model_would() {
        let spent = Mutex::new(BTreeMap::new());
        let start = Instant::now();
        let made = |agent: &str, after: Duration| {
            let at = start + after;
            (0..1000).filter(|_| in_pace(&spent, agent, at)).count()
        };
        assert_eq!(made("a", Duration::ZERO), 40);
        assert_eq!(made("b", Duration::ZERO), 40, "each has its own");
        assert_eq!(made("a", Duration::from_secs(1)), 20);
        assert_eq!(
            made("a", Duration::from_secs(60)),
            40,
            "and no more saved up"
        );
        assert_eq!(spent.lock().unwrap().len(), 1, "who is still is forgotten");
    }

    #[test]
    fn no_agent_keeps_another_out() {
        static TAKEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let take = |agent: &str| Place::take(&TAKEN, agent);
        let mut one: Vec<Place> = std::iter::from_fn(|| take("a")).collect();
        assert_eq!(one.len(), MOST_OF_ONE);
        assert!(take("b").is_some());
        one.pop();
        assert!(take("a").is_some(), "its place is free again");
        let many: Vec<Place> = (0..100)
            .filter_map(|n| take(&format!("agent {n}")))
            .collect();
        assert_eq!(one.len() + many.len(), MOST_AT_ONCE);
        drop((one, many));
        assert!(TAKEN.lock().unwrap().is_empty());
    }

    #[test]
    fn an_address_can_go_without_pictures() {
        assert!(declines_screenshots(Some("screenshots=0")));
        assert!(declines_screenshots(Some("a=b&screenshots=false")));
        assert!(!declines_screenshots(Some("screenshots=1")));
        assert!(!declines_screenshots(None));
    }
}
