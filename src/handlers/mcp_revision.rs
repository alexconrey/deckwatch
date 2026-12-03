//! The two MCP protocol revisions deckwatch serves side by side, 2026-07-28
//! and 2025-11-25, with mcp-k8s's protocol helpers (`mcp_k8s::mcp::revision`,
//! `streamable_http` and `extension`).
//!
//! [`route`] decides per request:
//!
//! - A request whose `params._meta` carries
//!   `io.modelcontextprotocol/protocolVersion` is a 2026-07-28 request, served
//!   statelessly by [`serve`]: no session, `resultType` and deckwatch's
//!   identity on every result, caching hints on the cacheable ones, and the
//!   revision's error codes and HTTP statuses. `initialize`, `ping` and
//!   `logging/setLevel` don't exist there.
//! - `initialize`, and every request without that `_meta`, is served per
//!   2025-11-25, exactly as before 2026-07-28 support
//!   (`super::mcp::handle_mcp`).
//! - A 2026-07-28 request whose `MCP-Protocol-Version`, `Mcp-Method` or
//!   `Mcp-Name` header is missing or disagrees with its body, or that names a
//!   version deckwatch doesn't serve that way, is refused before dispatch,
//!   with `400 Bad Request`.
//! - A 2026-07-28 notification is accepted and dropped: `202 Accepted`, no
//!   body.
//!
//! MCP extensions ([`extensions`]: the Skills extension, see
//! `handlers::mcp_skills`) are declared in `server/discover` and offered
//! every 2026-07-28 request the core methods don't serve, and every
//! `resources/read`. Like mcp-k8s, deckwatch serves them on 2026-07-28 only,
//! so the 2025-11-25 `initialize` result is unchanged, and only 2026-07-28
//! `tools/list` results point tool descriptions at skills.

use axum::http::{HeaderMap, StatusCode};
use mcp_k8s::mcp::extension::{ExtensionRequest, Extensions};
use mcp_k8s::mcp::revision::{
    self, CacheHint, DiscoverResult, Era, Implementation, MethodResult, Rejection, RequestMeta,
    ServerCapabilities,
};
use mcp_k8s::mcp::streamable_http;
use serde_json::{json, Value};

use super::mcp::{
    self, error_response_with, success_response, JsonRpcError, JsonRpcRequest, JsonRpcResponse,
};
use super::mcp_skills::Skills;
use super::mcp_telemetry::RequestContext;
use crate::state::AppState;

/// The caching hints of 2026-07-28 results built from the settings:
/// `server/discover` (the instructions) and `tools/list` (the guardrails and
/// the MCP Tuning hints). Fresh for a minute, so a settings change reaches
/// clients soon, and private, since they carry the operator's guidance.
pub const SETTINGS_CACHE: CacheHint = CacheHint::private(60_000);

/// The caching hints of 2026-07-28 results that change only with deckwatch's
/// version (`prompts/list`).
pub const STATIC_CACHE: CacheHint = CacheHint::public(300_000);

/// deckwatch's identity: `serverInfo` in the `initialize` result, and
/// `_meta["io.modelcontextprotocol/serverInfo"]` on 2026-07-28 results.
pub fn server_info() -> Implementation {
    Implementation::new("deckwatch", env!("CARGO_PKG_VERSION"))
}

/// The core capabilities, as `initialize` has always declared them.
/// `server/discover` adds `resources` and the [`extensions`]
/// ([`discover_capabilities`]).
pub fn capabilities() -> ServerCapabilities {
    ServerCapabilities::new()
        .with("tools", json!({}))
        .with("prompts", json!({}))
}

/// The capabilities `server/discover` declares: the core ones, `resources`
/// (the Skills extension serves its files as resources), and `extensions`.
pub fn discover_capabilities(extensions: &Extensions) -> ServerCapabilities {
    extensions.declare(capabilities().with("resources", json!({})))
}

/// The MCP extensions deckwatch serves on 2026-07-28: the Skills extension,
/// with the built-in skills and the skills of the plugins loaded now.
pub async fn extensions(state: &AppState) -> Extensions {
    let plugins = state.plugins.read().await;
    Extensions::new().with_shared(super::mcp_skills::registry(&plugins))
}

/// How a message is served.
#[derive(Debug)]
pub enum Route {
    /// A 2026-07-28 notification, accepted and dropped: none needs handling.
    Drop,
    /// A 2026-07-28 request refused before dispatch: a header that
    /// disagrees with the body, invalid `_meta`, or an unsupported version.
    Rejected(Rejection),
    /// 2025-11-25: the `initialize` handshake and everything without
    /// 2026-07-28 `_meta`.
    Legacy,
    /// 2026-07-28, described by the request's own `_meta`.
    Modern(RequestMeta),
}

/// Decide how to serve `request`, with the HTTP `headers` it came with.
pub fn route(request: &JsonRpcRequest, headers: &HeaderMap) -> Route {
    if request.id.is_none() {
        // Notifications aren't classified (they get no response to carry an
        // error). 2025-11-25 ones are served as before.
        let modern =
            revision::has_modern_envelope(&request.params) || header_names_modern_version(headers);
        return if modern { Route::Drop } else { Route::Legacy };
    }
    match revision::classify_request(&request.method, &request.params, Some(headers)) {
        Ok(Era::Legacy) => Route::Legacy,
        Ok(Era::Modern(meta)) => Route::Modern(meta),
        Err(rejection) => Route::Rejected(rejection),
    }
}

/// Whether the `MCP-Protocol-Version` header names a 2026-07-28 revision.
fn header_names_modern_version(headers: &HeaderMap) -> bool {
    headers
        .get(streamable_http::MCP_PROTOCOL_VERSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| revision::is_modern_version(v.trim()))
}

/// What `POST /mcp` sends back for one message.
pub struct Reply {
    /// `None` for a notification: no body.
    pub response: Option<JsonRpcResponse>,
    /// Always `200 OK` on 2025-11-25.
    pub status: StatusCode,
}

impl Reply {
    /// A 2025-11-25 reply: `200 OK`, with or without a body.
    pub fn legacy(response: Option<JsonRpcResponse>) -> Self {
        Self {
            response,
            status: StatusCode::OK,
        }
    }

    /// A 2026-07-28 request refused before dispatch, with the rejection's
    /// status (`400 Bad Request`).
    pub fn rejected(request: &JsonRpcRequest, rejection: Rejection) -> Self {
        Self {
            response: Some(error_response_with(request, rejection.error)),
            status: rejection.status,
        }
    }

    /// A dropped 2026-07-28 notification: `202 Accepted`, no body.
    pub fn dropped() -> Self {
        Self {
            response: None,
            status: StatusCode::ACCEPTED,
        }
    }

    /// A 2026-07-28 result: `200 OK`.
    fn ok(response: JsonRpcResponse) -> Self {
        Self {
            response: Some(response),
            status: StatusCode::OK,
        }
    }

    /// A 2026-07-28 error, with the HTTP status the revision gives its code
    /// (`404 Not Found` for an unknown method, `200 OK` for most).
    fn error(request: &JsonRpcRequest, error: JsonRpcError) -> Self {
        Self {
            status: streamable_http::status_for_error(error.code),
            response: Some(error_response_with(request, error)),
        }
    }

    /// Whether the request failed: a JSON-RPC error, or a tool that ran and
    /// failed (a 2026-07-28 `isError` result).
    pub fn failed(&self) -> bool {
        self.response.as_ref().is_some_and(|r| {
            r.error.is_some()
                || r.result
                    .as_ref()
                    .is_some_and(|result| result["isError"] == true)
        })
    }
}

/// Serve a 2026-07-28 request: statelessly, with `resultType` and
/// deckwatch's identity on every result, caching hints on the cacheable ones,
/// and no `-32000` codes. Methods the core doesn't serve go to the
/// `extensions`, then are method not found (`404`).
pub async fn serve(
    state: &AppState,
    request: &JsonRpcRequest,
    meta: &RequestMeta,
    ctx: &RequestContext,
    extensions: &Extensions,
) -> Reply {
    let method = request.method.as_str();
    let outcome = match method {
        "server/discover" => Ok(MethodResult::cacheable(
            discover(state, extensions).await,
            SETTINGS_CACHE,
        )),
        "tools/list" => outcome(
            mcp::handle_tools_list(state, request, Skills::Served).await,
            Some(SETTINGS_CACHE),
        ),
        "tools/call" => tools_call(state, request, ctx).await,
        "prompts/list" => outcome(mcp::handle_prompts_list(request), Some(STATIC_CACHE)),
        "prompts/get" => outcome(mcp::handle_prompts_get(request), None),
        // The extensions' resources (the skills' SKILL.md files): they change
        // with the plugins loaded.
        "resources/list" => Ok(MethodResult::cacheable(
            json!({ "resources": extensions.resources() }),
            SETTINGS_CACHE,
        )),
        "resources/templates/list" => Ok(MethodResult::cacheable(
            json!({ "resourceTemplates": [] }),
            STATIC_CACHE,
        )),
        // Everything else, including what 2026-07-28 removed (initialize,
        // ping, logging/setLevel, resources/subscribe). A resource no
        // extension serves isn't found.
        _ => match extensions
            .handle(ExtensionRequest::new(method, &request.params, Some(meta)))
            .await
        {
            Some(outcome) => outcome,
            None if method == "resources/read" => Err(match request.params["uri"].as_str() {
                Some(uri) => JsonRpcError::resource_not_found(uri),
                None => JsonRpcError::invalid_params("'uri' must be a string"),
            }),
            None => Err(JsonRpcError::method_not_found(method)),
        },
    };
    match outcome {
        Ok(mut result) => {
            // Every cacheable result carries hints, whoever produced it.
            if revision::is_cacheable_method(method) && result.cache.is_none() {
                result.cache = Some(CacheHint::default());
            }
            Reply::ok(success_response(
                request,
                result.into_complete(&server_info()),
            ))
        }
        Err(error) => Reply::error(request, error),
    }
}

/// The `server/discover` result: the supported versions, the capabilities
/// with the extensions declared, the same instructions as `initialize`, and
/// deckwatch's identity.
async fn discover(state: &AppState, extensions: &Extensions) -> Value {
    let capabilities = discover_capabilities(extensions);
    let mut result = DiscoverResult::new(server_info(), &capabilities).cache(SETTINGS_CACHE);
    if let Some(instructions) = mcp::server_instructions(state).await {
        result = result.instructions(instructions);
    }
    result.to_json()
}

/// A 2026-07-28 `tools/call`. A tool that ran and failed, or that a
/// guardrail refused, is an `isError` result, so the model sees why, as the
/// specification requires; an unknown tool is invalid params (`-32602`).
async fn tools_call(
    state: &AppState,
    request: &JsonRpcRequest,
    ctx: &RequestContext,
) -> Result<MethodResult, JsonRpcError> {
    let content = |text: String| json!([{ "type": "text", "text": text }]);
    match mcp::run_tool_call(state, request, ctx).await {
        Some(Ok(output)) => Ok(MethodResult::new(json!({ "content": content(output) }))),
        Some(Err(error)) => Ok(MethodResult::new(
            json!({ "content": content(error), "isError": true }),
        )),
        None => Err(JsonRpcError::invalid_params(mcp::unknown_tool(request))),
    }
}

/// A 2025-11-25 handler's response as a 2026-07-28 outcome: its result, with
/// `cache`, or its error.
fn outcome(
    response: JsonRpcResponse,
    cache: Option<CacheHint>,
) -> Result<MethodResult, JsonRpcError> {
    match response.error {
        Some(error) => Err(error),
        None => Ok(MethodResult {
            result: response.result.unwrap_or_else(|| json!({})),
            cache,
        }),
    }
}

#[cfg(test)]
#[path = "mcp_revision_tests.rs"]
mod tests;
