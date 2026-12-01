//! Conformance of `POST /mcp` on both protocol revisions, through the real
//! handler: the 2026-07-28 specification's examples (`server/discover`, the
//! cacheable lists, `tools/call`, the error examples), its Streamable HTTP
//! header rules, statelessness and notifications, and the 2025-11-25 path
//! pinned to what it was before 2026-07-28 support. Modelled on mcp-k8s's
//! protocol tests.

use axum::extract::State;
use axum::http::header::HeaderName;
use axum::response::IntoResponse;
use axum::Json;
use futures::future::BoxFuture;
use mcp_k8s::mcp::extension::Extension;
use serde_json::json;

use super::*;
use crate::handlers::mcp_telemetry::SESSION_HEADER;

const LATEST: &str = "2026-07-28";

async fn state() -> (tempfile::TempDir, AppState) {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = crate::plugin_fixture::test_state(dir.path(), vec![], None).await;
    (dir, state)
}

/// The `_meta` of the specification's example requests.
fn example_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": LATEST,
        "io.modelcontextprotocol/clientInfo": {"name": "ExampleClient", "version": "1.0.0"},
        "io.modelcontextprotocol/clientCapabilities": {}
    })
}

/// A 2026-07-28 request: `params` plus the example `_meta`.
fn modern(id: Value, method: &str, mut params: Value) -> Value {
    params["_meta"] = example_meta();
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

/// A 2025-11-25 request.
fn legacy(id: Value, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

/// The headers a conforming 2026-07-28 client sends with `body`.
fn standard_headers(body: &Value) -> Vec<(String, String)> {
    let method = body["method"].as_str().unwrap().to_string();
    let mut headers = vec![
        ("MCP-Protocol-Version".to_string(), LATEST.to_string()),
        ("Mcp-Method".to_string(), method.clone()),
    ];
    if let Some(field) = streamable_http::mcp_name_field(&method) {
        if let Some(value) = body["params"][field].as_str() {
            headers.push(("Mcp-Name".to_string(), value.to_string()));
        }
    }
    headers
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn header_map(headers: &[(String, String)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.append(
            HeaderName::from_bytes(name.as_bytes()).unwrap(),
            value.parse().unwrap(),
        );
    }
    map
}

/// A conforming 2026-07-28 request, routed: the request and its `_meta`.
fn modern_request(body: Value) -> (JsonRpcRequest, RequestMeta) {
    let headers = header_map(&standard_headers(&body));
    let request: JsonRpcRequest = serde_json::from_value(body).unwrap();
    match route(&request, &headers) {
        Route::Modern(meta) => (request, meta),
        other => panic!("not a 2026-07-28 request: {other:?}"),
    }
}

/// POST one message to `/mcp` as axum calls the handler: the status, the
/// response headers and the JSON body (`Null` when there is none).
async fn post(
    state: &AppState,
    headers: &[(String, String)],
    body: Value,
) -> (StatusCode, HeaderMap, Value) {
    let request: JsonRpcRequest = serde_json::from_value(body).expect("JSON-RPC request");
    let response = mcp::handle_mcp(State(state.clone()), header_map(headers), Json(request))
        .await
        .into_response();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("JSON body")
    };
    (status, headers, body)
}

/// A conforming 2026-07-28 request: the example `_meta` and the standard
/// headers.
async fn post_modern(
    state: &AppState,
    id: Value,
    method: &str,
    params: Value,
) -> (StatusCode, Value) {
    let body = modern(id, method, params);
    let (status, _, body) = post(state, &standard_headers(&body), body).await;
    (status, body)
}

fn assert_complete(result: &Value) {
    assert_eq!(result["resultType"], "complete", "{result}");
    assert_eq!(
        result["_meta"]["io.modelcontextprotocol/serverInfo"],
        json!({"name": "deckwatch", "version": env!("CARGO_PKG_VERSION")}),
        "{result}"
    );
}

fn assert_cache(result: &Value, ttl_ms: u64, scope: &str) {
    assert_eq!(result["ttlMs"], json!(ttl_ms), "{result}");
    assert_eq!(result["cacheScope"], scope, "{result}");
}

/// No 2026-07-28 field on a 2025-11-25 result.
fn assert_legacy(result: &Value) {
    for key in ["resultType", "ttlMs", "cacheScope", "_meta"] {
        assert!(result.get(key).is_none(), "{key} in {result}");
    }
}

// --- 2026-07-28 -------------------------------------------------------------

#[tokio::test]
async fn discover_example() {
    // examples/DiscoverRequest/server-discover-request.json
    let (_dir, state) = state().await;
    let (status, resp) =
        post_modern(&state, json!("discover-1"), "server/discover", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(resp["id"], "discover-1");
    let result = &resp["result"];
    assert_complete(result);
    assert_cache(result, 60_000, "private");
    assert_eq!(result["supportedVersions"], json!([LATEST, "2025-11-25"]));
    // The core capabilities, and an extensions object even without any.
    assert_eq!(
        result["capabilities"],
        json!({"tools": {}, "prompts": {}, "extensions": {}})
    );
    // The same instructions as initialize.
    let (_, _, init) = post(
        &state,
        &[],
        legacy(
            json!(1),
            "initialize",
            json!({"protocolVersion": "2025-11-25"}),
        ),
    )
    .await;
    assert!(result["instructions"]
        .as_str()
        .is_some_and(|i| !i.is_empty()));
    assert_eq!(result["instructions"], init["result"]["instructions"]);
}

#[tokio::test]
async fn cacheable_list_examples() {
    // examples/List{Tools,Prompts}Request
    let (_dir, state) = state().await;
    let (status, tools) = post_modern(&state, json!("tools-list"), "tools/list", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_complete(&tools["result"]);
    assert_cache(&tools["result"], 60_000, "private");
    // The same tools, in the same order, as on 2025-11-25.
    let (_, _, before) = post(&state, &[], legacy(json!(2), "tools/list", json!({}))).await;
    assert_eq!(tools["result"]["tools"], before["result"]["tools"]);
    assert!(tools["result"]["tools"].as_array().unwrap().len() > 100);

    let (status, prompts) = post_modern(&state, json!(3), "prompts/list", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_complete(&prompts["result"]);
    assert_cache(&prompts["result"], 300_000, "public");
    assert_eq!(prompts["result"]["prompts"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn call_tool_and_get_prompt() {
    let (_dir, state) = state().await;
    let (status, resp) = post_modern(
        &state,
        json!("call-tool-example"),
        "tools/call",
        json!({"name": "list_templates", "arguments": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let result = &resp["result"];
    assert_complete(result);
    assert!(result.get("ttlMs").is_none(), "tools/call isn't cacheable");
    assert!(result.get("isError").is_none(), "{result}");
    assert!(result["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("web-app"));

    // A tool that ran and failed is a result the model sees, not a
    // JSON-RPC error.
    let (status, resp) = post_modern(
        &state,
        json!(2),
        "tools/call",
        json!({"name": "get_gitops", "arguments": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let result = &resp["result"];
    assert_complete(result);
    assert_eq!(result["isError"], true, "{result}");
    assert!(result["content"][0]["text"]
        .as_str()
        .is_some_and(|t| !t.is_empty()));
    assert!(resp.get("error").is_none());

    // examples/CallToolRequest names a tool deckwatch doesn't have:
    // examples/InvalidParamsError/unknown-tool.json.
    let (status, resp) = post_modern(
        &state,
        json!("call-tool-example"),
        "tools/call",
        json!({"name": "get_weather", "arguments": {"location": "New York"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        resp["error"],
        json!({"code": -32602, "message": "Unknown tool: get_weather"})
    );

    let (status, resp) = post_modern(
        &state,
        json!("get-prompt-example"),
        "prompts/get",
        json!({"name": "pre-deployment-check"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_complete(&resp["result"]);
    assert!(resp["result"]["messages"].is_array());
    assert!(resp["result"].get("ttlMs").is_none());
    let (status, resp) = post_modern(
        &state,
        json!(3),
        "prompts/get",
        json!({"name": "code_review", "arguments": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(resp["error"]["code"], -32602);
}

#[tokio::test]
async fn removed_and_unknown_methods_are_method_not_found() {
    let (_dir, state) = state().await;
    for method in [
        "initialize",
        "ping",
        "logging/setLevel",
        "resources/subscribe",
        "resources/unsubscribe",
        "subscriptions/listen",
        "notifications/initialized",
        // deckwatch doesn't declare resources.
        "resources/list",
        "resources/read",
        "skills/list",
        "unknown/method",
    ] {
        let (status, resp) = post_modern(&state, json!(500), method, json!({})).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method}");
        assert_eq!(resp["id"], 500, "{method}");
        assert_eq!(resp["error"]["code"], -32601, "{method}");
    }
}

#[tokio::test]
async fn version_and_meta_errors() {
    let (_dir, state) = state().await;
    // examples/UnsupportedProtocolVersionError/unsupported-version.json
    let mut body = modern(json!(1), "server/discover", json!({}));
    body["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!("1900-01-01");
    let headers = pairs(&[
        ("MCP-Protocol-Version", "1900-01-01"),
        ("Mcp-Method", "server/discover"),
    ]);
    let (status, _, resp) = post(&state, &headers, body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        resp,
        json!({"jsonrpc": "2.0", "id": 1, "error": {
            "code": -32022,
            "message": "Unsupported protocol version",
            "data": {"supported": [LATEST, "2025-11-25"], "requested": "1900-01-01"}
        }})
    );

    // 2025-11-25 is reached through initialize, not per-request _meta.
    let mut body = modern(json!(2), "tools/list", json!({}));
    body["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!("2025-11-25");
    let headers = pairs(&[
        ("MCP-Protocol-Version", "2025-11-25"),
        ("Mcp-Method", "tools/list"),
    ]);
    let (status, _, resp) = post(&state, &headers, body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["error"]["code"], -32022);
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("initialize"),
        "{resp}"
    );

    // A missing required _meta field is invalid params.
    let mut body = modern(json!(104), "server/discover", json!({}));
    body["params"]["_meta"]
        .as_object_mut()
        .unwrap()
        .remove("io.modelcontextprotocol/clientCapabilities");
    let (status, _, resp) = post(&state, &standard_headers(&body), body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["error"]["code"], -32602);

    // clientInfo is optional.
    let mut body = modern(json!(105), "server/discover", json!({}));
    body["params"]["_meta"]
        .as_object_mut()
        .unwrap()
        .remove("io.modelcontextprotocol/clientInfo");
    let (status, _, resp) = post(&state, &standard_headers(&body), body).await;
    assert_eq!(status, StatusCode::OK);
    assert_complete(&resp["result"]);

    // server/discover without _meta, and a 2026-07-28 header on a request
    // without it.
    for headers in [
        vec![],
        standard_headers(&legacy(json!(0), "server/discover", json!({}))),
    ] {
        let (status, _, resp) = post(
            &state,
            &headers,
            legacy(json!(101), "server/discover", json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{headers:?}");
        assert_eq!(resp["error"]["code"], -32602, "{headers:?}");
    }
    let headers = pairs(&[
        ("MCP-Protocol-Version", LATEST),
        ("Mcp-Method", "tools/list"),
    ]);
    let (status, _, resp) = post(
        &state,
        &headers,
        legacy(json!(102), "tools/list", json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["error"]["code"], -32602);
}

#[tokio::test]
async fn header_mismatches_are_rejected() {
    let (_dir, state) = state().await;
    let body = modern(
        json!(1),
        "tools/call",
        json!({"name": "list_templates", "arguments": {}}),
    );
    let reject = [
        (
            "version mismatch",
            pairs(&[
                ("MCP-Protocol-Version", "2025-11-25"),
                ("Mcp-Method", "tools/call"),
                ("Mcp-Name", "list_templates"),
            ]),
        ),
        (
            "version missing",
            pairs(&[("Mcp-Method", "tools/call"), ("Mcp-Name", "list_templates")]),
        ),
        (
            "method missing",
            pairs(&[
                ("MCP-Protocol-Version", LATEST),
                ("Mcp-Name", "list_templates"),
            ]),
        ),
        (
            "method mismatch",
            pairs(&[
                ("MCP-Protocol-Version", LATEST),
                ("Mcp-Method", "tools/list"),
                ("Mcp-Name", "list_templates"),
            ]),
        ),
        (
            "method case",
            pairs(&[
                ("MCP-Protocol-Version", LATEST),
                ("Mcp-Method", "TOOLS/CALL"),
                ("Mcp-Name", "list_templates"),
            ]),
        ),
        (
            "method repeated",
            pairs(&[
                ("MCP-Protocol-Version", LATEST),
                ("Mcp-Method", "tools/call"),
                ("Mcp-Method", "tools/call"),
                ("Mcp-Name", "list_templates"),
            ]),
        ),
        (
            "name missing",
            pairs(&[
                ("MCP-Protocol-Version", LATEST),
                ("Mcp-Method", "tools/call"),
            ]),
        ),
        (
            "name mismatch",
            pairs(&[
                ("MCP-Protocol-Version", LATEST),
                ("Mcp-Method", "tools/call"),
                ("Mcp-Name", "list_plugins"),
            ]),
        ),
        (
            "bad base64",
            pairs(&[
                ("MCP-Protocol-Version", LATEST),
                ("Mcp-Method", "tools/call"),
                ("Mcp-Name", "=?base64?SGVs!!!bG8=?="),
            ]),
        ),
    ];
    for (case, headers) in reject {
        let (status, _, resp) = post(&state, &headers, body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{case}");
        assert_eq!(resp["error"]["code"], -32020, "{case}: {resp}");
        assert_eq!(resp["id"], 1, "{case}");
    }

    let accept = [
        (
            "lowercase names",
            pairs(&[
                ("mcp-protocol-version", LATEST),
                ("mcp-method", "tools/call"),
                ("mcp-name", "list_templates"),
            ]),
        ),
        (
            "uppercase names",
            pairs(&[
                ("MCP-PROTOCOL-VERSION", LATEST),
                ("MCP-METHOD", "tools/call"),
                ("MCP-NAME", "list_templates"),
            ]),
        ),
        (
            "whitespace",
            pairs(&[
                ("MCP-Protocol-Version", LATEST),
                ("Mcp-Method", "tools/call"),
                ("Mcp-Name", "  list_templates  "),
            ]),
        ),
        // base64("list_templates")
        (
            "base64",
            pairs(&[
                ("MCP-Protocol-Version", LATEST),
                ("Mcp-Method", "tools/call"),
                ("Mcp-Name", "=?base64?bGlzdF90ZW1wbGF0ZXM=?="),
            ]),
        ),
    ];
    for (case, headers) in accept {
        let (status, _, resp) = post(&state, &headers, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{case}: {resp}");
        assert!(resp["result"]["content"].is_array(), "{case}: {resp}");
    }

    // Mcp-Name mirrors prompts/get's name too.
    let body = modern(
        json!(2),
        "prompts/get",
        json!({"name": "pre-deployment-check"}),
    );
    let headers = pairs(&[
        ("MCP-Protocol-Version", LATEST),
        ("Mcp-Method", "prompts/get"),
        ("Mcp-Name", "deployment-readiness-check"),
    ]);
    let (status, _, resp) = post(&state, &headers, body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["error"]["code"], -32020);

    // An initialize claiming 2026-07-28 in its header is a mismatch too.
    let headers = pairs(&[
        ("MCP-Protocol-Version", LATEST),
        ("Mcp-Method", "initialize"),
    ]);
    let (status, _, resp) = post(
        &state,
        &headers,
        legacy(
            json!(3),
            "initialize",
            json!({"protocolVersion": "2025-11-25"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["error"]["code"], -32020);
}

#[tokio::test]
async fn no_sessions_on_2026_07_28() {
    let (_dir, state) = state().await;
    // A session id from an older client is ignored, and none is issued.
    let body = modern(json!(1), "server/discover", json!({}));
    let mut headers = standard_headers(&body);
    headers.push(("Mcp-Session-Id".to_string(), "stale-session".to_string()));
    let (status, resp_headers, resp) = post(&state, &headers, body).await;
    assert_eq!(status, StatusCode::OK);
    assert_complete(&resp["result"]);
    assert!(!resp_headers.contains_key(SESSION_HEADER));

    // A session deckwatch issued doesn't describe a 2026-07-28 request: its
    // own _meta does.
    let (_, init_headers, _) = post(
        &state,
        &[],
        legacy(
            json!(2),
            "initialize",
            json!({"protocolVersion": "2025-11-25", "clientInfo": {"name": "old", "version": "1"}}),
        ),
    )
    .await;
    let session = init_headers[SESSION_HEADER].to_str().unwrap().to_string();
    let mut map = HeaderMap::new();
    map.insert(SESSION_HEADER, session.parse().unwrap());
    let mut ctx = RequestContext::from_headers(&map);
    assert_eq!(
        ctx.client().and_then(|c| c.name.as_deref()),
        Some("old"),
        "2025-11-25: the session's client"
    );
    let (_, meta) = modern_request(modern(json!(3), "tools/list", json!({})));
    ctx.describe_modern(&meta);
    assert!(ctx.session.is_none());
    assert_eq!(
        ctx.client().and_then(|c| c.name.as_deref()),
        Some("ExampleClient")
    );
    assert_eq!(ctx.protocol_version.as_deref(), Some(LATEST));
}

#[tokio::test]
async fn notifications_are_accepted_and_dropped() {
    let (_dir, state) = state().await;
    // A 2026-07-28 notification: _meta, or the version header, or both.
    let with_meta = json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": {"requestId": 7, "_meta": example_meta()}});
    let without_meta =
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 7}});
    let header = pairs(&[
        ("MCP-Protocol-Version", LATEST),
        ("Mcp-Method", "notifications/cancelled"),
    ]);
    for (case, headers, body) in [
        ("_meta", vec![], with_meta.clone()),
        ("_meta and headers", header.clone(), with_meta),
        ("header", header, without_meta),
        (
            "unknown notification",
            vec![],
            json!({"jsonrpc": "2.0", "method": "notifications/whatever",
                "params": {"_meta": example_meta()}}),
        ),
    ] {
        let (status, _, resp) = post(&state, &headers, body).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{case}");
        assert_eq!(resp, Value::Null, "{case}");
    }
}

#[tokio::test]
async fn extensions_plug_into_discover_and_dispatch() {
    /// An extension with one method and its own `echo://` resources.
    struct Echo;

    impl Extension for Echo {
        fn id(&self) -> &str {
            "com.example/echo"
        }

        fn settings(&self) -> Value {
            json!({"loud": true})
        }

        fn handle<'a>(
            &'a self,
            request: ExtensionRequest<'a>,
        ) -> BoxFuture<'a, Option<Result<MethodResult, JsonRpcError>>> {
            Box::pin(async move {
                match (request.method, request.uri()) {
                    ("echo/list", _) => Some(Ok(MethodResult::cacheable(
                        json!({"echoes": [], "modern": request.meta.is_some()}),
                        CacheHint::public(1_000),
                    ))),
                    ("resources/read", Some(uri)) if uri.starts_with("echo://") => {
                        // No hint: deckwatch adds the default.
                        Some(Ok(MethodResult::new(
                            json!({"contents": [{"uri": uri, "text": "hi"}]}),
                        )))
                    }
                    _ => None,
                }
            })
        }
    }

    let (_dir, state) = state().await;
    let extensions = Extensions::new().with(Echo);
    let serve_one = |body: Value| {
        let state = state.clone();
        let extensions = extensions.clone();
        async move {
            let (request, meta) = modern_request(body);
            let reply = serve(
                &state,
                &request,
                &meta,
                &RequestContext::default(),
                &extensions,
            )
            .await;
            (reply.status, serde_json::to_value(reply.response).unwrap())
        }
    };

    let (_, resp) = serve_one(modern(json!(1), "server/discover", json!({}))).await;
    assert_eq!(
        resp["result"]["capabilities"]["extensions"],
        json!({"com.example/echo": {"loud": true}})
    );
    // Extension methods get the same envelope as core results.
    let (status, resp) = serve_one(modern(json!(2), "echo/list", json!({}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_complete(&resp["result"]);
    assert_cache(&resp["result"], 1_000, "public");
    assert_eq!(resp["result"]["modern"], true);
    // A cacheable core method answered by an extension always has hints.
    let (_, resp) = serve_one(modern(
        json!(3),
        "resources/read",
        json!({"uri": "echo://a"}),
    ))
    .await;
    assert_eq!(resp["result"]["contents"][0]["text"], "hi");
    assert_cache(&resp["result"], 0, "private");
    // What no extension serves is still method not found.
    let (status, resp) = serve_one(modern(json!(4), "echo/missing", json!({}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(resp["error"]["code"], -32601);
}

#[test]
fn a_tool_error_result_counts_as_a_failed_request() {
    let request: JsonRpcRequest =
        serde_json::from_value(legacy(json!(1), "tools/call", json!({}))).unwrap();
    let ok = Reply::ok(success_response(&request, json!({"content": []})));
    assert!(!ok.failed());
    let tool_error = Reply::ok(success_response(
        &request,
        json!({"content": [], "isError": true}),
    ));
    assert!(tool_error.failed());
    assert!(Reply::error(&request, JsonRpcError::invalid_params("x")).failed());
    assert!(!Reply::dropped().failed());
}

// --- 2025-11-25: unchanged --------------------------------------------------

/// The `initialize` result, pinned: what deckwatch answered before
/// 2026-07-28 support. No extensions, no `resources`, no 2026-07-28 fields,
/// and a session.
#[tokio::test]
async fn initialize_is_unchanged() {
    let (_dir, state) = state().await;
    // 2025-11-25 basic/lifecycle, "Initialization".
    let body = legacy(
        json!(1),
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {"roots": {"listChanged": true}, "sampling": {}, "elicitation": {"form": {}}},
            "clientInfo": {"name": "ExampleClient", "title": "Example Client", "version": "1.0.0"}
        }),
    );
    let (status, headers, resp) = post(
        &state,
        &pairs(&[("MCP-Protocol-Version", "2025-11-25")]),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers.contains_key(SESSION_HEADER),
        "initialize starts a session"
    );
    assert_eq!(
        headers[axum::http::header::CONTENT_TYPE],
        "application/json"
    );
    let instructions = [
        "Before recommending CPU or memory limit increases for any deployment, \
         always check actual resource utilization first using the get_metrics tool. \
         Do not recommend increases based on deployment config alone.",
        "When configuring GitOps (set_gitops), always use HTTPS repository URLs. \
         Do not use SSH URLs (git@). HTTPS is required for credential-based auth \
         in this environment.",
        "Secrets are namespace-scoped. Do not reference or reuse secrets from other \
         namespaces. If an application needs third-party API credentials, it must have \
         its own secret in its own namespace.",
        "When the AWS RDS plugin is enabled for an application, do not add IRSA annotations \
         (eks.amazonaws.com/role-arn) to service accounts manually. The plugin manages \
         service account creation and annotation automatically via provision_resource.",
        mcp_k8s::mcp::SERVER_INSTRUCTIONS,
    ]
    .join("\n\n");
    assert_eq!(
        resp,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "protocolVersion": "2025-11-25",
                "capabilities": {"tools": {}, "prompts": {}},
                "serverInfo": {"name": "deckwatch", "version": env!("CARGO_PKG_VERSION")},
                "instructions": instructions,
            }
        })
    );

    // An initialize without a header, or asking for another version, gets
    // the same handshake.
    for params in [json!({}), json!({"protocolVersion": "2024-11-05"})] {
        let (status, _, resp) = post(&state, &[], legacy(json!(2), "initialize", params)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(resp["result"]["protocolVersion"], "2025-11-25");
        assert_legacy(&resp["result"]);
    }
}

#[tokio::test]
async fn legacy_requests_are_served_as_before() {
    let (_dir, state) = state().await;
    let header = pairs(&[("MCP-Protocol-Version", "2025-11-25")]);
    for headers in [vec![], header] {
        // 2025-11-25 basic/utilities/ping.
        let (status, _, resp) =
            post(&state, &headers, legacy(json!("ping-1"), "ping", json!({}))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            resp,
            json!({"jsonrpc": "2.0", "id": "ping-1", "result": {}})
        );

        for method in ["tools/list", "prompts/list"] {
            let (status, resp_headers, resp) =
                post(&state, &headers, legacy(json!(1), method, json!({}))).await;
            assert_eq!(status, StatusCode::OK, "{method}");
            assert_legacy(&resp["result"]);
            assert!(!resp_headers.contains_key(SESSION_HEADER));
        }

        let (status, _, resp) = post(
            &state,
            &headers,
            legacy(
                json!(3),
                "tools/call",
                json!({"name": "list_templates", "arguments": {}}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_legacy(&resp["result"]);
        assert!(resp["result"]["content"][0]["text"].as_str().is_some());

        // Tool failures and unknown tools stay JSON-RPC errors, with 200.
        let (status, _, resp) = post(
            &state,
            &headers,
            legacy(
                json!(4),
                "tools/call",
                json!({"name": "get_gitops", "arguments": {}}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(resp["error"]["code"], -32000, "{resp}");
        let (status, _, resp) = post(
            &state,
            &headers,
            legacy(
                json!(5),
                "tools/call",
                json!({"name": "get_weather", "arguments": {}}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            resp["error"],
            json!({"code": -32000, "message": "Unknown tool: get_weather"})
        );

        // Unknown and 2026-07-28 methods are 200 with -32601.
        for method in ["bogus/method", "skills/list"] {
            let (status, _, resp) =
                post(&state, &headers, legacy(json!(6), method, json!({}))).await;
            assert_eq!(status, StatusCode::OK, "{method}");
            assert_eq!(resp["error"]["code"], -32601, "{method}");
        }

        // notifications/initialized is still answered with an empty 200.
        let (status, _, resp) = post(
            &state,
            &headers,
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(resp, Value::Null);
    }
}

#[test]
fn capabilities_are_the_ones_initialize_always_declared() {
    assert_eq!(
        capabilities().to_initialize_json(),
        json!({"tools": {}, "prompts": {}})
    );
    assert_eq!(
        serde_json::to_value(server_info()).unwrap(),
        json!({"name": "deckwatch", "version": env!("CARGO_PKG_VERSION")})
    );
}
