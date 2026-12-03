//! Streamable HTTP MCP (Model Context Protocol) server endpoint.
//!
//! Exposes deckwatch-specific tools (applications, GitOps, templates)
//! alongside 160+ generic Kubernetes tools from the mcp-k8s upstream library.
//! Serves protocol revisions 2026-07-28 and 2025-11-25 side by side
//! (`handlers::mcp_revision` decides per request).
//!
//! Wire up: `POST /mcp` in the public API router.

use std::cell::Cell;
use std::time::Instant;

use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::IntoResponse;
use axum::Json;
use mcp_k8s::telemetry::{
    self, semconv, ActionClass, ClientInfo, ToolCall, ToolCallSummary, W3cTraceContext,
};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
use tracing::{Instrument, Span};

use super::mcp_audit;
use super::mcp_deployments;
use super::mcp_guardrails;
use super::mcp_revision::{self, Reply, Route};
use super::mcp_schema;
use super::mcp_skills;
use super::mcp_telemetry::{self, DeckwatchTool, RequestContext};
use crate::audit;
use crate::entities::applications as apps_entity;
use crate::entities::{
    agent_feedback, application_plugin_resources, application_plugins, builds, gitops_configs,
};
use crate::handlers::applications;
use crate::handlers::{application_resources, gitops, ingresses, monitoring, settings, templates};
use crate::state::AppState;
use sea_orm::sea_query::{Expr, Func};

// ---------------------------------------------------------------------------
// JSON-RPC 2.0 types: the mcp-k8s library's, so errors keep their `data`
// (the supported versions of an unsupported-protocol-version error, ...).
// ---------------------------------------------------------------------------

pub use mcp_k8s::mcp::{
    error_response, error_response_with, method_not_found, success_response, JsonRpcError,
    JsonRpcRequest, JsonRpcResponse,
};

// ---------------------------------------------------------------------------
// Main handler
// ---------------------------------------------------------------------------

/// The MCP protocol version the `initialize` handshake negotiates.
const PROTOCOL_VERSION: &str = mcp_k8s::mcp::revision::LEGACY_PROTOCOL_VERSION;

/// The prompts `prompts/list` offers.
const PROMPTS: &[&str] = &["pre-deployment-check", "deployment-readiness-check"];

/// `POST /mcp`. Each request runs in one SERVER span (see
/// `handlers::mcp_telemetry`) and ends with one duration metric event and one
/// log line.
///
/// A request whose `params._meta` carries its protocol version is served
/// statelessly per 2026-07-28 (`mcp_revision::serve`); every other request,
/// `initialize` included, exactly as before 2026-07-28 support.
pub async fn handle_mcp(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<JsonRpcRequest>,
) -> impl IntoResponse {
    let start = Instant::now();
    // Decided before the span: a 2026-07-28 request describes its client
    // and protocol version itself, and has no session.
    let route = mcp_revision::route(&request, &headers);
    let mut ctx = RequestContext::from_headers(&headers);
    if let Route::Modern(meta) = &route {
        ctx.describe_modern(meta);
    }
    let span = mcp_telemetry::request_span(
        &request.method,
        span_target(&request),
        request.id.as_ref(),
        &ctx,
    );
    // The remote parent must be set before the span is first entered, and
    // reading the trace id starts the span, so this order matters.
    crate::telemetry::set_remote_parent(
        &span,
        W3cTraceContext::from_meta(&request.params).as_ref(),
        ctx.http_trace.as_ref(),
    );
    ctx.trace_id = crate::telemetry::trace_id(&span);
    if let Some(trace_id) = &ctx.trace_id {
        span.record(semconv::TRACE_ID, trace_id.as_str());
    }
    let request_span = span.clone();

    async move {
        // A tools/call that's dispatched reports its request itself: through
        // the ToolCall, or with finish_operation when no tool ran.
        let tool_call_reported =
            request.method == "tools/call" && matches!(route, Route::Legacy | Route::Modern(_));
        let mut session_id = None;
        let reply = match route {
            // 2025-11-25: exactly as before 2026-07-28 support.
            Route::Legacy => Reply::legacy(match request.method.as_str() {
                "notifications/initialized" => None,
                "initialize" => {
                    let response = handle_initialize(&state, &request).await;
                    if response.error.is_none() {
                        session_id = Some(start_session(&request, &request_span));
                    }
                    Some(response)
                }
                "ping" => Some(success_response(&request, serde_json::json!({}))),
                "tools/list" => {
                    Some(handle_tools_list(&state, &request, mcp_skills::Skills::NotServed).await)
                }
                "tools/call" => Some(handle_tool_call_in(&state, &request, &ctx).await),
                "prompts/list" => Some(handle_prompts_list(&request)),
                "prompts/get" => Some(handle_prompts_get(&request)),
                _ => Some(method_not_found(&request)),
            }),
            Route::Modern(meta) => {
                let extensions = mcp_revision::extensions(&state).await;
                mcp_revision::serve(&state, &request, &meta, &ctx, &extensions).await
            }
            Route::Rejected(rejection) => Reply::rejected(&request, rejection),
            Route::Drop => Reply::dropped(),
        };

        let error = reply.response.as_ref().and_then(|r| r.error.as_ref());
        if let Some(error) = error {
            telemetry::record_rpc_status(&request_span, i64::from(error.code));
        }
        if !tool_call_reported {
            let error_type = error.map(|e| e.code.to_string());
            telemetry::finish_operation(&request.method, start.elapsed(), error_type.as_deref());
        }
        let status = if reply.failed() { "error" } else { "ok" };
        crate::metrics::record_mcp_request(
            mcp_telemetry::metric_method(&request.method),
            status,
            start.elapsed().as_secs_f64(),
        );

        let Some(response) = reply.response else {
            return reply.status.into_response();
        };
        let mut http = (
            reply.status,
            [(header::CONTENT_TYPE, "application/json")],
            Json(response),
        )
            .into_response();
        if let Some(value) = session_id.and_then(|id| HeaderValue::from_str(&id).ok()) {
            http.headers_mut()
                .insert(mcp_telemetry::SESSION_HEADER, value);
        }
        http
    }
    .instrument(span)
    .await
}

/// The tool or prompt name for the request span's name, only if deckwatch
/// serves it: a client-supplied name is unbounded.
fn span_target(request: &JsonRpcRequest) -> Option<&str> {
    let name = request.params["name"].as_str()?;
    let served = match request.method.as_str() {
        "tools/call" => {
            mcp_telemetry::deckwatch_tool(name).is_some() || telemetry::is_known_tool(name)
        }
        "prompts/get" => PROMPTS.contains(&name),
        _ => false,
    };
    served.then_some(name)
}

/// Start a session for the client that just initialized, and record its
/// self-reported name and version on the request span. Returns the
/// `Mcp-Session-Id` for the response.
fn start_session(request: &JsonRpcRequest, span: &Span) -> String {
    // Self-reported by the client: a label, never an identity.
    let client = ClientInfo::from_initialize(&request.params);
    client.record(span);
    span.record(semconv::MCP_PROTOCOL_VERSION, PROTOCOL_VERSION);
    tracing::info!(
        { semconv::MCP_K8S_CLIENT_NAME } = client.name.as_deref(),
        { semconv::MCP_K8S_CLIENT_VERSION } = client.version.as_deref(),
        requested_protocol_version = client.protocol_version.as_deref(),
        "mcp client initialized"
    );
    let id = mcp_telemetry::sessions().start(client);
    span.record(semconv::MCP_SESSION_ID, id.as_str());
    id
}

// ---------------------------------------------------------------------------
// initialize
// ---------------------------------------------------------------------------

async fn handle_initialize(state: &AppState, request: &JsonRpcRequest) -> JsonRpcResponse {
    let mut result = serde_json::json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": mcp_revision::capabilities().to_initialize_json(),
        "serverInfo": mcp_revision::server_info(),
    });
    if let Some(instructions) = server_instructions(state).await {
        result["instructions"] = serde_json::Value::String(instructions);
    }
    success_response(request, result)
}

/// The server instructions: the `initialize` result's `instructions`
/// (2025-11-25) and the `server/discover` result's (2026-07-28). Built from
/// the settings on every call, so a change applies to the next request.
pub(super) async fn server_instructions(state: &AppState) -> Option<String> {
    let loaded = settings::load_settings_from_db(state).await;
    let tuning = loaded.mcp_tuning;
    let agent_feedback_enabled = loaded.agent_feedback_enabled;

    // Clients cut long instructions (Claude Code keeps the first 2,048
    // characters), so the fixed rules and the pointers to the skills come
    // first, then the operator's global guidance, then the Kubernetes tool
    // guidance, the plugin blocks and agent feedback. See
    // `handlers::mcp_skills` for the text.
    let mut instructions_parts: Vec<String> = vec![
        super::mcp_skills::RULES.to_string(),
        super::mcp_skills::SKILL_POINTERS.to_string(),
    ];
    if let Some(global) = tuning.global.filter(|s| !s.is_empty()) {
        instructions_parts.push(global);
    }
    instructions_parts.push(super::mcp_skills::KUBERNETES_TOOLS.to_string());

    // Inject per-plugin MCP tuning blocks from admin-saved values.
    {
        let plugins_guard = state.plugins.read().await;
        for plugin_cfg in &loaded.plugins {
            if !plugin_cfg.enabled || plugin_cfg.mcp_tuning.is_empty() {
                continue;
            }
            if let Some(loaded_plugin) = plugins_guard.iter().find(|p| p.name == plugin_cfg.name) {
                let mut lines: Vec<String> = Vec::new();
                for field in &loaded_plugin.metadata.mcp_tuning_fields {
                    if let Some(value) = plugin_cfg
                        .mcp_tuning
                        .get(&field.key)
                        .filter(|v| !v.is_empty())
                    {
                        lines.push(format!("{}: {}", field.label, value));
                    }
                }
                if !lines.is_empty() {
                    let display_name = if loaded_plugin.metadata.name.is_empty() {
                        &loaded_plugin.name
                    } else {
                        &loaded_plugin.metadata.name
                    };
                    instructions_parts.push(format!(
                        "[Plugin: {}]\n{}",
                        display_name,
                        lines.join("\n")
                    ));
                }
            }
        }
    }

    if agent_feedback_enabled {
        instructions_parts.push(
            "Agent feedback is enabled. If at any point you encounter missing tooling, \
             a suboptimal workflow, or a situation where better guidance would have led to a \
             better outcome — record it using `submit_agent_feedback`. Be specific: what were \
             you trying to do, what was missing, and what would have helped."
                .to_string(),
        );
    }

    (!instructions_parts.is_empty()).then(|| instructions_parts.join("\n\n"))
}

// ---------------------------------------------------------------------------
// tools/list — upstream mcp-k8s tools + deckwatch-specific tools
// ---------------------------------------------------------------------------

/// `tools/list`, on either revision: `skills` says whether the client's
/// revision serves skills.
pub(super) async fn handle_tools_list(
    state: &AppState,
    request: &JsonRpcRequest,
    skills: mcp_skills::Skills,
) -> JsonRpcResponse {
    let loaded = settings::load_settings_from_db(state).await;
    let tuning = loaded.mcp_tuning;
    let perms = mcp_permissions(&tuning);

    let tools = listed_tools(&perms, loaded.agent_feedback_enabled, skills)
        .into_iter()
        .map(|t| inject_mcp_hint(t, &tuning))
        .collect::<Vec<_>>();
    success_response(request, serde_json::json!({ "tools": tools }))
}

/// The tools `tools/list` offers under `perms`, each once: the mcp-k8s
/// tools `tool_definitions` allows (so `apply_manifest` only while it is on),
/// less the ones deckwatch doesn't serve
/// ([`mcp_guardrails::is_unserved`]), with deckwatch's definitions of the
/// mcp-k8s tools it replaces or serves itself, then deckwatch's own tools.
/// Where `skills` are served, the tools in `mcp_skills::TOOL_HINTS` point at
/// their skill.
pub(super) fn listed_tools(
    perms: &mcp_k8s::permissions::ActionPermissions,
    agent_feedback_enabled: bool,
    skills: mcp_skills::Skills,
) -> Vec<serde_json::Value> {
    let own = deckwatch_tool_definitions();
    let own_names: std::collections::HashSet<String> = own
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_string))
        .collect();
    let mut tools: Vec<serde_json::Value> = mcp_k8s::mcp::tool_definitions(perms)
        .into_iter()
        .filter_map(|tool| {
            let name = tool["name"].as_str()?;
            if mcp_guardrails::is_unserved(name) || own_names.contains(name) {
                return None;
            }
            Some(match name {
                // service_account support on the patch
                "update_deployment" => enhanced_update_deployment_tool_definition(),
                // YAML as well as JSON
                "apply_manifest" => apply_manifest_tool_definition(),
                // non-interactive, string command
                "exec_pod" => exec_pod_tool_definition(),
                _ => tool,
            })
        })
        .collect();
    tools.extend(own);
    if agent_feedback_enabled {
        tools.push(agent_feedback_tool_definition());
    }
    // Point the tools of common tasks at their skill, for clients that can
    // load it: a 2025-11-25 client would be told to load a skill it can't
    // see.
    if skills == mcp_skills::Skills::Served {
        tools = tools.into_iter().map(mcp_skills::with_skill_hint).collect();
    }
    tools
}

/// deckwatch's `apply_manifest`: mcp-k8s's, with YAML accepted too. It
/// keeps mcp-k8s's warnings and its `destructiveHint`, so MCP clients ask
/// the user before each call.
fn apply_manifest_tool_definition() -> serde_json::Value {
    serde_json::json!({
        "name": "apply_manifest",
        "description": "Raw server-side apply of an arbitrary Kubernetes manifest, given as YAML or JSON (like kubectl apply -f). UNRESTRICTED: unlike every other write tool it skips the workload guardrails, so it can create privileged pods, hostPath mounts, RBAC bindings, webhooks, CRDs and any other kind. Only the namespace allowlist still applies. Only call it when the user has explicitly asked for this manifest to be applied: show them the complete manifest and get their confirmation first. Never choose it yourself in place of a typed create_*/update_* tool, and never use it to get around a rejection from another tool. Returns the applied object's metadata (name, namespace, kind, resource_version).",
        // MCP tool annotations, as mcp-k8s sets them: clients such as Claude
        // Code ask the user before running a destructive tool.
        "annotations": {
            "title": "Apply raw manifest (unrestricted)",
            "readOnlyHint": false,
            "destructiveHint": true,
            "idempotentHint": true,
            "openWorldHint": false
        },
        "inputSchema": {
            "type": "object",
            "properties": {
                "manifest": { "type": "string", "description": "The Kubernetes manifest, as YAML or JSON" },
                "namespace": { "type": "string", "description": "Target namespace for a namespaced kind. Fills metadata.namespace when the manifest has none; if both are set they must match. Subject to the namespace allowlist." }
            },
            "required": ["manifest"],
            "additionalProperties": false
        }
    })
}

/// deckwatch's non-interactive `exec_pod`.
fn exec_pod_tool_definition() -> serde_json::Value {
    serde_json::json!({
        "name": "exec_pod",
        "description": "Run a command in a running pod container and return the output. For interactive shells, use the deckwatch UI instead.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "namespace": { "type": "string" },
                "pod_name": { "type": "string" },
                "command": { "type": "string", "description": "Command to run (e.g. 'ls /app' or 'cat /etc/hosts')" },
                "container": { "type": "string", "description": "Container name (required when pod has multiple containers)" }
            },
            "required": ["namespace", "pod_name", "command"],
            "additionalProperties": false
        }
    })
}

/// The definitions of every tool deckwatch serves itself
/// (`mcp_telemetry::DECKWATCH_TOOLS`), as `tools/list` lists them;
/// `submit_agent_feedback` is listed only when agent feedback is on.
pub(super) fn served_tool_definitions() -> Vec<serde_json::Value> {
    let mut tools = native_tool_definitions();
    tools.extend([
        create_deployment_tool_definition(),
        enhanced_update_deployment_tool_definition(),
        apply_manifest_tool_definition(),
        exec_pod_tool_definition(),
    ]);
    tools
}

/// `create_deployment` is mcp-k8s's: deckwatch serves it to run plugins,
/// with the same definition.
fn create_deployment_tool_definition() -> serde_json::Value {
    mcp_k8s::resources::deployment::tool_definitions()
        .into_iter()
        .find(|tool| tool["name"] == "create_deployment")
        .unwrap_or_default()
}

/// The definitions of deckwatch's native tools: every tool it serves itself
/// except the mcp-k8s tools it replaces. `mcp_schema` checks calls of these
/// against their `inputSchema`.
pub(super) fn native_tool_definitions() -> Vec<serde_json::Value> {
    let mut tools = deckwatch_tool_definitions();
    tools.push(agent_feedback_tool_definition());
    tools
}

/// Map a tool name to its resource group for hint injection.
fn mcp_resource_group(name: &str) -> Option<&'static str> {
    // Check specific deckwatch tools first to avoid ambiguous pattern matches.
    if matches!(
        name,
        "create_application"
            | "list_applications"
            | "get_application"
            | "restart_application"
            | "scale_application"
            | "list_templates"
    ) {
        return Some("applications");
    }
    if name.contains("gitops") || name.contains("build") || name == "trigger_build" {
        return Some("gitops");
    }
    if name.contains("plugin")
        || matches!(
            name,
            "list_application_resources"
                | "provision_resource"
                | "deprovision_resource"
                | "refresh_resource"
        )
    {
        return Some("plugins");
    }
    if name == "enable_monitoring" || name == "disable_monitoring" || name.contains("monitor") {
        return Some("deployments");
    }
    // Pattern-based groups — ordered from most to least specific.
    if name.contains("ingress") {
        return Some("ingresses");
    }
    if name.contains("namespace") {
        return Some("namespaces");
    }
    if name.contains("deployment")
        || matches!(
            name,
            "scale_deployment" | "restart_deployment" | "rollback_deployment"
        )
    {
        return Some("deployments");
    }
    if name.contains("pod") {
        return Some("pods");
    }
    if name.contains("secret") {
        return Some("secrets");
    }
    if name.contains("node") {
        return Some("nodes");
    }
    if name.contains("pvc") || name.contains("storageclass") || name.contains("storage") {
        return Some("storage");
    }
    None
}

/// Append the relevant org hint to a tool's description, if one is configured.
fn inject_mcp_hint(mut tool: serde_json::Value, tuning: &settings::McpTuning) -> serde_json::Value {
    let name = tool
        .get("name")
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string();
    let hint = match mcp_resource_group(&name) {
        Some("namespaces") => tuning.namespaces.as_deref(),
        Some("deployments") => tuning.deployments.as_deref(),
        Some("applications") => tuning.applications.as_deref(),
        Some("gitops") => tuning.gitops.as_deref(),
        Some("ingresses") => tuning.ingresses.as_deref(),
        Some("pods") => tuning.pods.as_deref(),
        Some("secrets") => tuning.secrets.as_deref(),
        Some("nodes") => tuning.nodes.as_deref(),
        Some("storage") => tuning.storage.as_deref(),
        Some("plugins") => tuning.plugins.as_deref(),
        _ => None,
    };
    if let Some(hint) = hint.filter(|h| !h.is_empty()) {
        if let Some(desc) = tool.get("description").and_then(|d| d.as_str()) {
            let new_desc = format!("{desc}\n\n[Org guidance: {hint}]");
            tool["description"] = serde_json::Value::String(new_desc);
        }
    }
    tool
}

fn deckwatch_tool_definitions() -> Vec<serde_json::Value> {
    vec![
        serde_json::json!({
            "name": "create_application",
            "description": "Create a new deckwatch application in a namespace. Optionally seeds a starter deployment from a template and creates an ingress.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "name": { "type": "string", "description": "Application name (lowercase alphanumeric or '-', max 53 chars)" },
                    "description": { "type": "string" },
                    "template_id": { "type": "string", "enum": ["web-app", "worker", "cron-job", "static-site"] },
                    "create_deployment": { "type": "boolean", "description": "Seed a starter deployment (default: true)" },
                    "ingress_host": { "type": "string", "description": "If set, creates an ingress with this hostname using the default ingress template" },
                    "ingress_template": { "type": "string", "description": "Ingress template name to use (from Settings). Uses default template if not specified." }
                },
                "required": ["namespace", "name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "list_applications",
            "description": "List deckwatch applications in a namespace, or in every allowed namespace when namespace is omitted or empty. Returns name, namespace, and member deployment names.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string", "description": "Kubernetes namespace. Omit or pass an empty string for all namespaces." }
                },
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "get_application",
            "description": "Get detailed information about a deckwatch application: member deployments, associated plugin names, and provisioned infrastructure resource states.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "name": { "type": "string" }
                },
                "required": ["namespace", "name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "restart_application",
            "description": "Rollout-restart all member deployments of a deckwatch application concurrently by stamping a restartedAt annotation.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "name": { "type": "string" }
                },
                "required": ["namespace", "name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "scale_application",
            "description": "Scale all member deployments of a deckwatch application to the given replica count concurrently.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "name": { "type": "string" },
                    "replicas": { "type": "integer", "minimum": 0 }
                },
                "required": ["namespace", "name", "replicas"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "list_templates",
            "description": "List available deployment templates with pre-filled payloads.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        serde_json::json!({
            "name": "set_gitops",
            "description": "Enable GitOps for a deployment — poll a git repo, build with Kaniko, auto-deploy.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "deployment_name": { "type": "string" },
                    "repo_url": { "type": "string", "description": "Git repository URL. Must use HTTPS (not SSH). Example: https://github.com/org/repo" },
                    "branch": { "type": "string" },
                    "dockerfile_path": { "type": "string" },
                    "docker_context": { "type": "string" },
                    "oci_repository": { "type": "string", "description": "Defaults to internal registry if available" },
                    "token_secret": { "type": "string", "description": "Name of a shared token from Settings (looked up by display name)" },
                    "token": { "type": "string", "description": "Per-app git token (encrypted and stored on this gitops config). Use instead of token_secret for project-scoped tokens." },
                    "git_auth_user": { "type": "string", "description": "Auto-detected: oauth2 for GitLab, x-access-token for GitHub" },
                    "poll_interval_seconds": { "type": "integer" },
                    "webhook_enabled": { "type": "boolean", "description": "Enable or disable webhook-based build triggering for this deployment" },
                    "webhook_secret": { "type": "string", "description": "Shared secret for signing/verifying webhook payloads. Stored in a per-deployment Kubernetes Secret; never returned on GET." }
                },
                "required": ["namespace", "deployment_name", "repo_url"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "get_gitops",
            "description": "Get GitOps configuration and last build status for a deployment (reads from deckwatch database).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "name": { "type": "string" }
                },
                "required": ["namespace", "name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "trigger_build",
            "description": "Trigger a GitOps build for a deployment. Clones the repo, builds a container image with Kaniko, and deploys it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "name": { "type": "string", "description": "Deployment name" }
                },
                "required": ["namespace", "name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "create_ingress",
            "description": "Create a Kubernetes Ingress resource. Automatically creates a backing ClusterIP Service if one doesn't exist. Supports ingress templates for pre-configured annotations.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "name": { "type": "string", "description": "Ingress name" },
                    "host": { "type": "string", "description": "Hostname for the ingress rule (e.g. myapp.example.com)" },
                    "service_name": { "type": "string", "description": "Backend service name" },
                    "service_port": { "type": "integer", "description": "Backend service port (default: 80)" },
                    "path": { "type": "string", "description": "URL path (default: /)" },
                    "path_type": { "type": "string", "description": "Path matching type (default: Prefix)" },
                    "ingress_class": { "type": "string", "description": "IngressClass name" },
                    "template": { "type": "string", "description": "Ingress template name from Settings. Applies default annotations and ingress class." },
                    "annotations": { "type": "object", "description": "Additional annotations (merged with template, request wins)", "additionalProperties": { "type": "string" } }
                },
                "required": ["namespace", "name", "service_name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "update_ingress",
            "description": "Update an existing Kubernetes Ingress resource (host, paths, annotations, TLS).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "name": { "type": "string" },
                    "host": { "type": "string" },
                    "service_name": { "type": "string" },
                    "service_port": { "type": "integer" },
                    "path": { "type": "string" },
                    "path_type": { "type": "string" },
                    "ingress_class": { "type": "string" },
                    "annotations": { "type": "object", "additionalProperties": { "type": "string" } }
                },
                "required": ["namespace", "name", "service_name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "list_ingress_templates",
            "description": "List available ingress templates configured in deckwatch Settings. Templates provide pre-configured annotations and ingress class for creating ingresses.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        serde_json::json!({
            "name": "create_ingress_template",
            "description": "Create a new ingress template in deckwatch Settings. Templates define default annotations and ingress class applied when creating ingresses.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Template name (e.g. 'internal-alb', 'public-nginx')" },
                    "ingress_class": { "type": "string", "description": "IngressClass name (e.g. 'alb', 'nginx')" },
                    "annotations": { "type": "object", "description": "Default annotations as key-value pairs", "additionalProperties": { "type": "string" } },
                    "is_default": { "type": "boolean", "description": "Set as the default template for new ingresses (default: false)" }
                },
                "required": ["name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "update_ingress_template",
            "description": "Update an existing ingress template. Only modifies template-owned annotations on ingresses that use it — user-added annotations are preserved.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Template name to update" },
                    "ingress_class": { "type": "string" },
                    "annotations": { "type": "object", "description": "New annotations (replaces template annotations, user annotations preserved)", "additionalProperties": { "type": "string" } },
                    "is_default": { "type": "boolean" }
                },
                "required": ["name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "delete_ingress_template",
            "description": "Delete an ingress template from deckwatch Settings.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Template name to delete" }
                },
                "required": ["name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "list_builds",
            "description": "List recent GitOps builds for a deployment with status and logs. Returns the last 20 builds from the database, including captured build logs that persist after Job cleanup.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "deployment_name": { "type": "string" }
                },
                "required": ["namespace", "deployment_name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "get_build_log",
            "description": "Fetch a single build's log by job name from the database. Useful for diagnosing a specific failed build after its Kubernetes Job has been cleaned up.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "deployment_name": { "type": "string" },
                    "job_name": { "type": "string", "description": "Build group job name (e.g. myapp-build-abc1234)" }
                },
                "required": ["namespace", "deployment_name", "job_name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "watch_build",
            "description": "Poll a GitOps build until it completes (success or failed) and return the final status and build log. Blocks until the build finishes or 600 seconds elapse. Defaults to the most recent build job if job_name is not specified.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "deployment_name": { "type": "string" },
                    "job_name": { "type": "string", "description": "Build job name to watch (e.g. myapp-build-abc1234). Defaults to the most recent build job." }
                },
                "required": ["namespace", "deployment_name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "generate_local_build",
            "description": "Generate a local docker run command that reproduces a deployment's Kaniko build locally. Useful for diagnosing build failures without pushing commits.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "deployment_name": { "type": "string" },
                    "platform": { "type": "string", "description": "Target platform (default: linux/amd64)" },
                    "local_context": { "type": "string", "description": "Local path to the repo/build context (default: '.')" },
                    "no_push": { "type": "boolean", "description": "Add --no-push flag (default: true)" }
                },
                "required": ["namespace", "deployment_name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "get_monitoring",
            "description": "Get Prometheus monitoring configuration for a deployment. Returns whether a PodMonitor is enabled, the scrape port, path, interval, and matching pod count.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "deployment_name": { "type": "string" }
                },
                "required": ["namespace", "deployment_name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "enable_monitoring",
            "description": "Enable Prometheus metrics scraping for a deployment by creating a PodMonitor. Configures the scrape port, path, and interval.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "deployment_name": { "type": "string" },
                    "port": { "type": "string", "description": "Port name or number to scrape (default: auto-detected from deployment)" },
                    "path": { "type": "string", "description": "Metrics endpoint path (default: /metrics)" },
                    "interval": { "type": "string", "description": "Scrape interval (default: 30s)" }
                },
                "required": ["namespace", "deployment_name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "disable_monitoring",
            "description": "Disable Prometheus metrics scraping for a deployment by removing its PodMonitor.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "deployment_name": { "type": "string" }
                },
                "required": ["namespace", "deployment_name"],
                "additionalProperties": false
            }
        }),
        // ── Plugin management ──────────────────────────────────────────────
        serde_json::json!({
            "name": "list_plugins",
            "description": "List all configured plugins — name, enabled state, source, and whether each is currently loaded in memory and ready to run. For loaded plugins, also reports the plugin's self-reported `version`, the `sha256` and `wasm_size_bytes` of the exact WASM binary in memory, and `loaded_at` (RFC 3339). Compare `sha256` with `shasum -a 256` of a local file to verify which build is running; these fields are null when the plugin is not loaded.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "enable_plugin",
            "description": "Enable a configured plugin by name and load it. Updates settings, fetches the WASM binary and calls its metadata(), then returns whether it loaded. Fetch, checksum, metadata and version problems come back as plugin events, in a fenced block of untrusted plugin output.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Plugin name as configured in settings" }
                },
                "required": ["name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "disable_plugin",
            "description": "Disable a configured plugin by name. The plugin is removed from the in-memory set immediately — subsequent deployments will not run it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Plugin name as configured in settings" }
                },
                "required": ["name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "update_plugin_config",
            "description": "Update configuration fields of a named plugin without replacing the entire plugin definition. All fields are optional — only supplied fields are applied. Triggers a background WASM refetch when config changes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Plugin name as configured in settings" },
                    "config": {
                        "type": "object",
                        "description": "Static key-value pairs injected into the plugin's extism config (credentials, endpoints, etc.). Merges with existing config — use null values to remove keys. Values are strings; for key_value fields (see the plugin's config schema) pass either a JSON object of string values, e.g. {\"Team\": \"platform\"}, or that object as a JSON string.",
                        "additionalProperties": {
                            "anyOf": [
                                { "type": "string" },
                                { "type": "object", "additionalProperties": { "type": "string" } },
                                { "type": "null" }
                            ]
                        }
                    },
                    "inherit_env_keys": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Env var names to read from the deckwatch pod environment and inject into plugin config at invocation time. Replaces the existing list."
                    },
                    "inherit_env_file_keys": {
                        "type": "object",
                        "description": "Map of config_key → env_var_holding_file_path. Deckwatch reads each file and injects its content as the config key. Used for workload identity tokens (e.g. IRSA). Replaces the existing map.",
                        "additionalProperties": { "type": "string" }
                    },
                    "allowed_hosts": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Hosts the plugin can reach via extism's HTTP host function. Supports globs. Replaces the existing list."
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "associate_plugin",
            "description": "Associate a loaded plugin with an application. Once associated, the plugin reconciler will re-run the plugin against every deployment in the application every 30 seconds — regardless of whether the change came from deckwatch, kubectl, ArgoCD, or mcp-k8s. Idempotent: re-associating the same plugin is a no-op.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "application_name": { "type": "string", "description": "Application name (as created via create_application or the deckwatch UI)" },
                    "plugin_name": { "type": "string", "description": "Plugin name as configured in Settings (must be currently loaded)" }
                },
                "required": ["namespace", "application_name", "plugin_name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "disassociate_plugin",
            "description": "Remove a plugin association from an application. The plugin will no longer be reconciled against this application's deployments.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "application_name": { "type": "string" },
                    "plugin_name": { "type": "string" }
                },
                "required": ["namespace", "application_name", "plugin_name"],
                "additionalProperties": false
            }
        }),
        // ── Plugin resource management ─────────────────────────────────────
        serde_json::json!({
            "name": "list_application_resources",
            "description": "List all provisioned plugin resources for an application. Returns each resource's current state (injected env vars), the fields used at provision time, deployment annotations, injected sidecars, and status. Use this to audit what infrastructure is attached to an application before making changes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "application_name": { "type": "string", "description": "Application name (as created via create_application or the deckwatch UI)" }
                },
                "required": ["namespace", "application_name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "provision_resource",
            "description": "Provision a plugin-managed infrastructure resource for an application (e.g. an RDS database, S3 bucket). \
        The plugin runs its provision() function, returns injected env vars that are stamped into every deployment in the application, and the result is persisted. \
        Available resource_id values and required fields can be discovered via `list_plugins` (inspect the plugin metadata) or `list_application_resources` to see what is already provisioned. \
        Singleton resources (e.g. a database per app) will be rejected if one already exists.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "application_name": { "type": "string", "description": "Application name" },
                    "plugin_name": { "type": "string", "description": "Plugin name as configured in Settings (must be currently loaded)" },
                    "resource_id": { "type": "string", "description": "Resource identifier declared by the plugin (e.g. 'rds-postgres', 's3-bucket')" },
                    "fields": {
                        "type": "object",
                        "description": "Key-value input fields matching the plugin's declared ConfigField inputs (e.g. instance_class, storage_gb). All values must be strings.",
                        "additionalProperties": { "type": "string" }
                    }
                },
                "required": ["namespace", "application_name", "plugin_name", "resource_id"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "deprovision_resource",
            "description": "Deprovision (tear down) a plugin-managed infrastructure resource from an application. \
        WARNING: This calls the plugin's deprovision() function, which tears down the underlying cloud infrastructure (e.g. deletes an RDS instance or S3 bucket) and removes the injected env vars from all application deployments. \
        Deckwatch also deletes the Kubernetes objects the plugin asks for (ServiceAccounts and Jobs in the application's namespace only; a ServiceAccount still used by a workload is kept) and reports each one in kubernetes_resource_deletions. \
        This action is destructive and may result in data loss — confirm with the user before proceeding.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "application_name": { "type": "string" },
                    "plugin_name": { "type": "string", "description": "Plugin name as configured in Settings" },
                    "resource_id": { "type": "string", "description": "Resource identifier (e.g. 'rds-postgres')" }
                },
                "required": ["namespace", "application_name", "plugin_name", "resource_id"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "refresh_resource",
            "description": "Re-run provision() in-place for an already-provisioned plugin resource to refresh its state (e.g. after an RDS instance becomes available following initial provisioning). \
        Uses the fields stored at provision time — no new input required. \
        Useful when a resource is stuck in a 'provisioning' or intermediate state and the plugin is expected to return updated env vars once the underlying infrastructure is ready.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "application_name": { "type": "string" },
                    "plugin_name": { "type": "string", "description": "Plugin name as configured in Settings" },
                    "resource_id": { "type": "string", "description": "Resource identifier (e.g. 'rds-postgres')" }
                },
                "required": ["namespace", "application_name", "plugin_name", "resource_id"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "get_plugin_config",
            "description": "Get the current configuration of a loaded plugin, including all config field values (secrets masked), plus the loaded binary's `version`, `sha256`, `wasm_size_bytes` and `loaded_at` (null when not loaded). Use this to audit plugin settings or understand what is configured before making changes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Plugin name as configured in settings" }
                },
                "required": ["name"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "validate_plugin",
            "description": "Validate a plugin before adding it to settings. Fetches the WASM binary from a public GitHub or URL source, confirms it loads and exports an `apply` function, then dry-runs it with a configurable test context and reports which env vars (names, and the Secret or ConfigMap a value would come from; never values), sidecars and Kubernetes resources it would inject. The dry run gets no git token, no network access and nothing from deckwatch's environment or files: only `config` and the test context reach the plugin. Does not modify any state.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source": {
                        "type": "object",
                        "description": "Plugin source — settings plugins[].source, for a public GitHub repository or URL",
                        "properties": {
                            "type": { "type": "string", "enum": ["github", "url"] },
                            "repo": { "type": "string", "description": "GitHub owner/repo (type=github)" },
                            "ref":  { "type": "string", "description": "Git tag, branch, or SHA (type=github)" },
                            "path": { "type": "string", "description": "Path to the .wasm file within the repo or release" },
                            "use_release": { "type": "boolean", "description": "Fetch from GitHub Releases instead of raw file (type=github)" },
                            "url": { "type": "string", "description": "Full HTTPS URL (type=url)" }
                        },
                        "required": ["type"],
                        "additionalProperties": false
                    },
                    "config": {
                        "type": "object",
                        "description": "Key-value config passed to the plugin, which reads it via extism_pdk::config::get(). Use test values: the plugin's output is reported back, and it can't reach the network.",
                        "additionalProperties": { "type": "string" }
                    },
                    "test_namespace": {
                        "type": "string",
                        "description": "Namespace passed to the plugin's apply() function (default: default)"
                    },
                    "test_deployment": {
                        "type": "string",
                        "description": "Deployment name passed to apply() (default: test-deployment)"
                    },
                    "test_annotations": {
                        "type": "object",
                        "description": "Annotations passed to apply() — use these to trigger the plugin's opt-in checks",
                        "additionalProperties": { "type": "string" }
                    },
                    "test_labels": {
                        "type": "object",
                        "description": "Pod template labels passed to apply()",
                        "additionalProperties": { "type": "string" }
                    }
                },
                "required": ["source"],
                "additionalProperties": false
            }
        }),
    ]
}

/// Tool definition for `submit_agent_feedback`. Only included in `tools/list`
/// when `agent_feedback_enabled == true` in settings.
fn agent_feedback_tool_definition() -> serde_json::Value {
    serde_json::json!({
        "name": "submit_agent_feedback",
        "description": "Record feedback about missing tooling, suboptimal workflows, or situations where better guidance would have led to a better outcome. Use this whenever you encounter a gap in the available tools or documentation.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "category": {
                    "type": "string",
                    "enum": ["missing_tool", "mcp_tuning", "workflow", "documentation", "other"],
                    "description": "Category of the feedback"
                },
                "summary": {
                    "type": "string",
                    "description": "Short one-line description of the issue"
                },
                "detail": {
                    "type": "string",
                    "description": "Full description: what you were trying to do, what was missing, and what would have helped"
                },
                "suggested_tool_name": {
                    "type": "string",
                    "description": "If category is missing_tool: what the tool could be named"
                },
                "suggested_prompt": {
                    "type": "string",
                    "description": "If applicable: a suggested system prompt or guidance text that would have improved the outcome"
                }
            },
            "required": ["category", "summary", "detail"],
            "additionalProperties": false
        }
    })
}

// ---------------------------------------------------------------------------
// tools/call dispatch
// ---------------------------------------------------------------------------

/// `tools/call` outside any session, for tests.
#[cfg(test)]
async fn handle_tool_call(state: &AppState, request: &JsonRpcRequest) -> JsonRpcResponse {
    handle_tool_call_in(state, request, &RequestContext::default()).await
}

/// `tools/call`, with what the HTTP request said (session, trace id). On
/// 2025-11-25 a tool's failure, and an unknown tool, is a JSON-RPC error
/// (`-32000`), as it has always been.
async fn handle_tool_call_in(
    state: &AppState,
    request: &JsonRpcRequest,
    ctx: &RequestContext,
) -> JsonRpcResponse {
    let result = run_tool_call(state, request, ctx)
        .await
        .unwrap_or_else(|| Err(unknown_tool(request)));
    match result {
        Ok(text) => success_response(
            request,
            serde_json::json!({ "content": [{ "type": "text", "text": text }] }),
        ),
        Err(e) => error_response(request, -32000, &e),
    }
}

/// The error text for a `tools/call` naming a tool deckwatch doesn't serve.
pub(super) fn unknown_tool(request: &JsonRpcRequest) -> String {
    let tool_name = request.params["name"].as_str().unwrap_or("");
    format!("Unknown tool: {tool_name}")
}

/// Run a `tools/call` (both revisions): the tool's output or error,
/// sanitized and with deckwatch's setting hints, or `None` if no tool by
/// that name ran (reported as an unknown tool).
pub(super) async fn run_tool_call(
    state: &AppState,
    request: &JsonRpcRequest,
    ctx: &RequestContext,
) -> Option<Result<String, String>> {
    let params = &request.params;
    let tool_name = params["name"].as_str().unwrap_or("");
    let args = &params["arguments"];
    let start = Instant::now();

    let own = mcp_telemetry::deckwatch_tool(tool_name);
    let result = if own.is_some() || telemetry::is_known_tool(tool_name) {
        call_tool(state, ctx, tool_name, own, args).await
    } else {
        None
    };
    // No tool ran, so nothing reported the request yet. The client's tool
    // name stays out of telemetry: it is unbounded input.
    let Some(result) = result else {
        telemetry::finish_operation(
            semconv::TOOLS_CALL,
            start.elapsed(),
            Some(semconv::error_type::UNKNOWN_TOOL),
        );
        return None;
    };

    // Apply prompt-injection sanitization to pod log content before it is
    // embedded in the MCP response and potentially fed into an LLM context.
    // Pod stdout is untrusted input — anyone who can deploy a workload can
    // print adversarial text into it. See src/log_sanitize.rs for details.
    let result = if tool_name == "get_pod_logs" {
        result.map(|text| crate::log_sanitize::sanitize_logs(&text))
    } else if tool_name == "get_events" {
        // Event messages are untrusted too: deckwatch publishes plugin text
        // as Events, and any controller or workload with RBAC can write one.
        result.map(|text| fence_events(&text))
    } else {
        result
    };
    // mcp-k8s's refusals name its server's flags; add the deckwatch setting.
    Some(result.map_err(mcp_guardrails::with_setting_hint))
}

/// `get_events` output inside the untrusted-content fence, one line per
/// event as mcp-k8s formats it.
fn fence_events(text: &str) -> String {
    crate::log_sanitize::fence_untrusted(
        "KUBERNETES EVENTS",
        "the Kubernetes API (event messages can come from plugins, controllers and workloads)",
        &crate::log_sanitize::sanitize_logs(text),
    )
}

tokio::task_local! {
    /// Set by [`mcp_k8s_tool`] when a deckwatch tool hands its call to
    /// mcp-k8s: `deckwatch_mcp_tool_calls_total` leaves the call out.
    static DELEGATED: Cell<bool>;
}

/// A guardrail's refusal of a tool call.
struct Denial {
    /// `namespace_allowlist`, or the mcp-k8s permission rule.
    rule: String,
    /// The error the client gets.
    message: String,
}

/// The guardrail that refuses a call, checked before it runs:
///
/// - deckwatch's namespace allowlist, for the namespace the call targets
///   (its `namespace` argument, else an `apply_manifest` manifest's). Every
///   tool enforces it too; checking here records the refusal as a denial,
///   for reads as well, and covers tools that might miss it.
/// - mcp-k8s's permission settings, for mcp-k8s tools (including the ones
///   deckwatch intercepts): the same `ActionPermissions` mcp-k8s checks,
///   which turn `apply_manifest` off when the setting says so.
///
/// The workload policy runs inside mcp-k8s, on the object a tool builds, and
/// in deckwatch's own ingress tools, on the Ingress or ingress template they
/// write ([`check_ingress_policy`]).
fn guardrail(
    state: &AppState,
    perms: &mcp_k8s::permissions::ActionPermissions,
    tool: &str,
    args: &serde_json::Value,
    summary: &ToolCallSummary,
) -> Option<Denial> {
    let namespace = args
        .get("namespace")
        .and_then(serde_json::Value::as_str)
        .filter(|ns| !ns.is_empty())
        .or(summary.target.namespace.as_deref());
    if let Some(ns) = namespace.filter(|ns| !state.is_namespace_allowed(ns)) {
        return Some(Denial {
            rule: "namespace_allowlist".to_string(),
            message: crate::error::AppError::NamespaceNotAllowed(ns.to_string()).to_string(),
        });
    }
    if telemetry::is_known_tool(tool) {
        if let Some(rule) = perms.denied_by(tool) {
            let action = mcp_k8s::permissions::ActionPermissions::action_for_tool(tool);
            let message = if tool == "apply_manifest" && !perms.apply_manifest_enabled {
                mcp_guardrails::apply_manifest_disabled()
            } else {
                format!("action '{action}' is not allowed on this tool: {tool}")
            };
            return Some(Denial { rule, message });
        }
    }
    None
}

/// Run one tool call, deckwatch's own or mcp-k8s's: in one `ToolCall` (the
/// span attributes, duration metric event and log line), behind the
/// guardrails, and with its SEC-22 audit row. A call deckwatch hands to
/// mcp-k8s's `handle_tool` reports into the same `ToolCall`, so it is still
/// one call.
///
/// Returns `None` if no tool served it (mcp-k8s lists a few tools that
/// `handle_tool` doesn't serve, such as its multi-cluster ones).
async fn call_tool(
    state: &AppState,
    ctx: &RequestContext,
    name: &str,
    own: Option<&DeckwatchTool>,
    args: &serde_json::Value,
) -> Option<Result<String, String>> {
    let start = Instant::now();
    let action = own.map_or_else(|| ActionClass::for_tool(name), |tool| tool.action);
    let call = ToolCall::start_with_action(
        name,
        &mcp_telemetry::telemetry_arguments(name, args),
        action,
    );
    let perms = current_mcp_permissions(state).await;
    let denial = guardrail(state, &perms, name, args, call.summary());
    let audit = mcp_audit::audited(action, denial.is_some()).then(|| {
        let mut record = mcp_audit::CallRecord::new(name, own, action, call.summary(), args, ctx);
        if let Some(denial) = &denial {
            record.deny(&denial.rule);
        }
        mcp_audit::PendingAudit::new(&state.db, record, start)
    });

    if let Some(denial) = denial {
        call.deny(&denial.rule);
        let result = Err(denial.message);
        call.finish(&result);
        if let Some(audit) = audit {
            audit.finish(mcp_audit::Outcome::Denied);
        }
        // mcp-k8s never saw the call, so deckwatch counts it.
        crate::metrics::record_mcp_tool_call(name, "denied", start.elapsed().as_secs_f64());
        return Some(result);
    }

    let (result, delegated) = DELEGATED
        .scope(Cell::new(false), async {
            // REST handlers the tool reuses don't add audit rows of their
            // own: this call's row covers them.
            // Both dispatchers are large futures: boxed, so a call doesn't
            // need a deep stack (debug builds overflow test threads).
            let body = audit::within_mcp_call(async {
                match own {
                    // deckwatch's own tools run only with the arguments
                    // their schema declares.
                    Some(tool) => Some(match mcp_schema::check(tool.name, args) {
                        Ok(()) => Box::pin(dispatch_deckwatch_tool(state, tool.name, args)).await,
                        Err(e) => Err(e),
                    }),
                    None => {
                        Box::pin(mcp_k8s::mcp::handle_tool(
                            &mcp_k8s_client(state, &perms),
                            name,
                            args,
                        ))
                        .await
                    }
                }
            });
            let result = call.run(body).await;
            (result, own.is_none() || DELEGATED.with(Cell::get))
        })
        .await;

    let Some(result) = result else {
        call.abandon();
        if let Some(audit) = audit {
            audit.abandon();
        }
        return None;
    };
    call.finish(&result);
    if let Some(audit) = audit {
        audit.finish(if result.is_ok() {
            mcp_audit::Outcome::Ok
        } else {
            mcp_audit::Outcome::Error
        });
    }
    // deckwatch_mcp_tool_calls_total counts the calls deckwatch served
    // itself, as it always has. mcp-k8s counted the ones it ran in its own
    // Prometheus metrics until 0.8 removed them. The duration metric
    // reported through `call` (exported over OTLP) covers every call.
    if !delegated {
        let status = if result.is_ok() { "ok" } else { "error" };
        crate::metrics::record_mcp_tool_call(name, status, start.elapsed().as_secs_f64());
    }
    Some(result)
}

/// Dispatch one of deckwatch's own tools (`mcp_telemetry::DECKWATCH_TOOLS`).
async fn dispatch_deckwatch_tool(
    state: &AppState,
    name: &str,
    args: &serde_json::Value,
) -> Result<String, String> {
    match name {
        "create_application" => tool_create_application(state, args).await,
        "list_applications" => tool_list_applications(state, args).await,
        "get_application" => tool_get_application(state, args).await,
        "restart_application" => tool_restart_application(state, args).await,
        "scale_application" => tool_scale_application(state, args).await,
        "list_templates" => tool_list_templates(state).await,
        "set_gitops" => tool_configure_gitops(state, args).await,
        "get_gitops" => tool_get_gitops_status(state, args).await,
        "trigger_build" => tool_trigger_gitops_build(state, args).await,
        "create_ingress" => tool_create_ingress(state, args).await,
        "update_ingress" => tool_update_ingress(state, args).await,
        "list_ingress_templates" => tool_list_ingress_templates(state).await,
        "create_ingress_template" => tool_create_ingress_template(state, args).await,
        "update_ingress_template" => tool_update_ingress_template(state, args).await,
        "delete_ingress_template" => tool_delete_ingress_template(state, args).await,
        "list_builds" => tool_list_builds(state, args).await,
        "get_build_log" => tool_get_build_log(state, args).await,
        "watch_build" => tool_watch_build(state, args).await,
        "generate_local_build" => tool_generate_local_build(state, args).await,
        "get_monitoring" => tool_get_monitoring(state, args).await,
        "enable_monitoring" => tool_enable_monitoring(state, args).await,
        "disable_monitoring" => tool_disable_monitoring(state, args).await,
        "list_plugins" => tool_list_plugins(state).await,
        "enable_plugin" => tool_enable_plugin(state, args).await,
        "disable_plugin" => tool_disable_plugin(state, args).await,
        "update_plugin_config" => tool_update_plugin_config(state, args).await,
        "get_plugin_config" => tool_get_plugin_config(state, args).await,
        "validate_plugin" => tool_validate_plugin(state, args).await,
        "associate_plugin" => tool_associate_plugin(state, args).await,
        "disassociate_plugin" => tool_disassociate_plugin(state, args).await,
        "list_application_resources" => tool_list_application_resources(state, args).await,
        "provision_resource" => tool_provision_resource(state, args).await,
        "deprovision_resource" => tool_deprovision_resource(state, args).await,
        "refresh_resource" => tool_refresh_resource(state, args).await,
        "submit_agent_feedback" => tool_submit_agent_feedback(state, args).await,
        // Intercept create_deployment and update_deployment to run plugins
        // (and, on update, to add service_account support).
        "create_deployment" => tool_mcp_create_deployment(state, args).await,
        "update_deployment" => tool_mcp_update_deployment(state, args).await,
        // Intercept apply_manifest to accept YAML or JSON (upstream only handles JSON).
        "apply_manifest" => tool_mcp_apply_manifest(state, args).await,
        // Intercept exec_pod to avoid WebSocket upgrade failures in MCP context.
        "exec_pod" => tool_mcp_exec_pod(state, args).await,
        _ => Err(format!("Unknown tool: {name}")),
    }
}

/// The mcp-k8s permission settings for MCP calls, from the guardrail
/// settings (Settings → MCP Tuning, `mcp_tuning.guardrails`): every action
/// allowed, the workload policy, `apply_manifest` and Secret values as set
/// there. `tools/list` and every `tools/call` build them from the settings
/// they read, so a change applies to the next request.
fn mcp_permissions(tuning: &settings::McpTuning) -> mcp_k8s::permissions::ActionPermissions {
    tuning.effective_guardrails().permissions()
}

/// [`mcp_permissions`] from the stored settings, read on every tool call
/// from the database only (no Kubernetes API call). Never saved: the
/// defaults. Unreadable: the defaults with `apply_manifest` off, so a
/// database problem never relaxes a guardrail.
async fn current_mcp_permissions(state: &AppState) -> mcp_k8s::permissions::ActionPermissions {
    match settings::load_stored_settings(&state.db).await {
        Ok(stored) => mcp_permissions(&stored.map(|s| s.mcp_tuning).unwrap_or_default()),
        Err(e) => {
            tracing::warn!(
                error = %e,
                "can't read the MCP guardrail settings; using the defaults with apply_manifest off"
            );
            mcp_guardrails::McpGuardrails {
                apply_manifest_enabled: false,
                ..Default::default()
            }
            .permissions()
        }
    }
}

/// An mcp-k8s client for one call, with deckwatch's namespace allowlist.
fn mcp_k8s_client(
    state: &AppState,
    perms: &mcp_k8s::permissions::ActionPermissions,
) -> mcp_k8s::K8sClient {
    mcp_k8s::K8sClient::new(
        state.kube_client.clone(),
        state.allowed_namespaces.clone(),
        perms.clone(),
    )
}

// ---------------------------------------------------------------------------
// Deckwatch-specific tool implementations
// ---------------------------------------------------------------------------

async fn tool_get_gitops_status(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("namespace is required")?;
    let name = args["name"].as_str().ok_or("name is required")?;

    let _ = state.deployments_api(ns).map_err(|e| e.to_string())?;

    let app_id = format!("{ns}/{name}");
    let row = gitops_configs::Entity::find()
        .filter(gitops_configs::Column::ApplicationId.eq(&app_id))
        .one(&state.db)
        .await
        .map_err(|e| format!("db error: {e}"))?;

    match row {
        Some(r) => {
            let last_build_log = if let Some(ref job) = r.last_build_job {
                builds::Entity::find()
                    .filter(builds::Column::JobName.eq(job))
                    .one(&state.db)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|b| b.build_log)
            } else {
                None
            };

            let result = serde_json::json!({
                "enabled": true,
                "repo_url": r.repo_url,
                "branch": r.branch,
                "dockerfile_path": r.dockerfile_path,
                "docker_context": r.docker_context,
                "oci_repository": r.oci_repository,
                "poll_interval_seconds": r.poll_interval_seconds,
                "webhook_enabled": r.webhook_enabled,
                "last_commit_sha": r.last_commit_sha,
                "last_build_status": r.last_build_status,
                "last_build_job": r.last_build_job,
                "last_build_time": r.last_build_time.map(|t| t.to_string()),
                "last_build_error": r.last_build_error,
                "last_build_log": last_build_log,
            });
            serde_json::to_string_pretty(&result).map_err(|e| e.to_string())
        }
        None => Ok(format!("GitOps is not configured for {ns}/{name}.")),
    }
}

// ---------------------------------------------------------------------------
// Application-level MCP tools
// ---------------------------------------------------------------------------

/// Application rows for `list_applications`. An empty `ns` means every
/// namespace, matching the generic `list_*` tools; rows in namespaces outside
/// the allowlist are dropped.
async fn find_applications(state: &AppState, ns: &str) -> Result<Vec<apps_entity::Model>, String> {
    if !ns.is_empty() && !state.is_namespace_allowed(ns) {
        return Err(crate::error::AppError::NamespaceNotAllowed(ns.to_string()).to_string());
    }
    let mut query = apps_entity::Entity::find()
        .order_by_asc(apps_entity::Column::Namespace)
        .order_by_asc(apps_entity::Column::Name);
    if !ns.is_empty() {
        query = query.filter(apps_entity::Column::Namespace.eq(ns));
    }
    let rows = query
        .all(&state.db)
        .await
        .map_err(|e| format!("database error: {e}"))?;
    Ok(rows
        .into_iter()
        .filter(|row| state.is_namespace_allowed(&row.namespace))
        .collect())
}

async fn tool_list_applications(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ns = args["namespace"].as_str().unwrap_or_default();
    let rows = find_applications(state, ns).await?;

    let mut list = Vec::with_capacity(rows.len());
    for row in &rows {
        let dep_api = state
            .deployments_api(&row.namespace)
            .map_err(|e| e.to_string())?;
        let lp = kube::api::ListParams::default()
            .labels(&format!("deckwatch.io/application={}", row.name));
        let deps = dep_api.list(&lp).await.map_err(|e| e.to_string())?;
        let members: Vec<String> = deps
            .items
            .iter()
            .filter_map(|d| d.metadata.name.clone())
            .collect();
        list.push(serde_json::json!({
            "name": row.name,
            "namespace": row.namespace,
            "members": members,
        }));
    }

    serde_json::to_string_pretty(&serde_json::json!({ "applications": list }))
        .map_err(|e| e.to_string())
}

async fn tool_get_application(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("namespace is required")?;
    let name = args["name"].as_str().ok_or("name is required")?;

    let app_id = format!("{ns}/{name}");

    let _row = apps_entity::Entity::find_by_id(&app_id)
        .one(&state.db)
        .await
        .map_err(|e| format!("database error: {e}"))?
        .ok_or_else(|| format!("application '{name}' not found in namespace '{ns}'"))?;

    // Member deployments.
    let dep_api = state.deployments_api(ns).map_err(|e| e.to_string())?;
    let lp = kube::api::ListParams::default().labels(&format!("deckwatch.io/application={name}"));
    let deps = dep_api.list(&lp).await.map_err(|e| e.to_string())?;
    let members: Vec<String> = deps
        .items
        .iter()
        .filter_map(|d| d.metadata.name.clone())
        .collect();

    // Associated plugin names.
    let plugin_rows = application_plugins::Entity::find()
        .filter(application_plugins::Column::ApplicationId.eq(&app_id))
        .all(&state.db)
        .await
        .unwrap_or_default();
    let plugin_names: Vec<String> = plugin_rows.into_iter().map(|r| r.plugin_name).collect();

    // Provisioned resource states from application_plugin_resources.
    let resource_rows = application_plugin_resources::Entity::find()
        .filter(application_plugin_resources::Column::ApplicationId.eq(&app_id))
        .all(&state.db)
        .await
        .unwrap_or_default();
    let resources: Vec<serde_json::Value> = resource_rows
        .into_iter()
        .map(|r| {
            let state_json: serde_json::Value =
                serde_json::from_str(&r.state).unwrap_or(serde_json::Value::Null);
            let fields_json: serde_json::Value =
                serde_json::from_str(&r.fields).unwrap_or(serde_json::Value::Null);
            serde_json::json!({
                "plugin_name": r.plugin_name,
                "resource_id": r.resource_id,
                "fields": fields_json,
                "state": state_json,
            })
        })
        .collect();

    let result = serde_json::json!({
        "name": name,
        "namespace": ns,
        "members": members,
        "plugins": plugin_names,
        "provisioned_resources": resources,
    });

    serde_json::to_string_pretty(&result).map_err(|e| e.to_string())
}

async fn tool_restart_application(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("namespace is required")?;
    let name = args["name"].as_str().ok_or("name is required")?;

    let dep_api = state.deployments_api(ns).map_err(|e| e.to_string())?;
    let lp = kube::api::ListParams::default().labels(&format!("deckwatch.io/application={name}"));
    let deps = dep_api.list(&lp).await.map_err(|e| e.to_string())?;

    let dep_names: Vec<String> = deps
        .items
        .iter()
        .filter_map(|d| d.metadata.name.clone())
        .collect();

    let restart_ts = {
        use std::time::SystemTime;
        let d = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        format!("{}", d.as_secs())
    };

    let futures: Vec<_> = dep_names
        .iter()
        .map(|dep_name| {
            let dep_api = dep_api.clone();
            let dep_name = dep_name.clone();
            let ts = restart_ts.clone();
            async move {
                let patch = serde_json::json!({
                    "spec": {
                        "template": {
                            "metadata": {
                                "annotations": {
                                    "kubectl.kubernetes.io/restartedAt": ts
                                }
                            }
                        }
                    }
                });
                dep_api
                    .patch(
                        &dep_name,
                        &kube::api::PatchParams::default(),
                        &kube::api::Patch::Merge(&patch),
                    )
                    .await
                    .map(|_| dep_name.clone())
                    .map_err(|e| format!("{dep_name}: {e}"))
            }
        })
        .collect();

    let results = futures::future::join_all(futures).await;

    let mut restarted = Vec::new();
    let mut errors = Vec::new();
    for r in results {
        match r {
            Ok(dep_name) => restarted.push(dep_name),
            Err(e) => errors.push(e),
        }
    }

    if !errors.is_empty() {
        return Err(format!(
            "partial restart — succeeded: {:?}, failed: {:?}",
            restarted, errors
        ));
    }

    serde_json::to_string_pretty(&serde_json::json!({ "restarted": restarted }))
        .map_err(|e| e.to_string())
}

async fn tool_scale_application(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("namespace is required")?;
    let name = args["name"].as_str().ok_or("name is required")?;
    let replicas = args["replicas"]
        .as_i64()
        .ok_or("replicas is required and must be an integer")?
        .max(0) as i32;

    let dep_api = state.deployments_api(ns).map_err(|e| e.to_string())?;
    let lp = kube::api::ListParams::default().labels(&format!("deckwatch.io/application={name}"));
    let deps = dep_api.list(&lp).await.map_err(|e| e.to_string())?;

    let dep_names: Vec<String> = deps
        .items
        .iter()
        .filter_map(|d| d.metadata.name.clone())
        .collect();

    let futures: Vec<_> = dep_names
        .iter()
        .map(|dep_name| {
            let dep_api = dep_api.clone();
            let dep_name = dep_name.clone();
            async move {
                let patch = serde_json::json!({
                    "spec": { "replicas": replicas }
                });
                dep_api
                    .patch(
                        &dep_name,
                        &kube::api::PatchParams::default(),
                        &kube::api::Patch::Merge(&patch),
                    )
                    .await
                    .map(|_| dep_name.clone())
                    .map_err(|e| format!("{dep_name}: {e}"))
            }
        })
        .collect();

    let results = futures::future::join_all(futures).await;

    let mut scaled = Vec::new();
    let mut errors = Vec::new();
    for r in results {
        match r {
            Ok(dep_name) => scaled.push(dep_name),
            Err(e) => errors.push(e),
        }
    }

    if !errors.is_empty() {
        return Err(format!(
            "partial scale — succeeded: {:?}, failed: {:?}",
            scaled, errors
        ));
    }

    serde_json::to_string_pretty(&serde_json::json!({ "scaled": scaled, "replicas": replicas }))
        .map_err(|e| e.to_string())
}

async fn tool_list_templates(state: &AppState) -> Result<String, String> {
    let response = templates::list(State(state.clone()))
        .await
        .map_err(|e| format!("{e}"))?;
    serde_json::to_string_pretty(&response.0).map_err(|e| e.to_string())
}

async fn tool_create_application(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("namespace is required")?;
    let name = args["name"].as_str().ok_or("name is required")?;
    let description = args["description"].as_str().map(|s| s.to_string());
    let template_id = args["template_id"].as_str().map(|s| s.to_string());
    let create_deployment = args["create_deployment"].as_bool().unwrap_or(true);

    let req = applications::ApplicationRequest {
        name: name.to_string(),
        description,
        git: None,
        create_deployment: Some(create_deployment),
        template_id,
    };

    // The Ingress for `ingress_host` (with its ingress template's
    // annotations) is built and checked against the guardrails first, so a
    // call they refuse creates nothing.
    let ingress = match args["ingress_host"].as_str() {
        Some(host) => {
            let ingress_req = ingresses::CreateIngressRequest {
                name: name.to_string(),
                host: Some(host.to_string()),
                paths: vec![ingresses::IngressPathInput {
                    path: "/".to_string(),
                    path_type: Some("Prefix".to_string()),
                    service_name: name.to_string(),
                    service_port: 80,
                }],
                ingress_class: None,
                annotations: None,
                tls: None,
                template: args["ingress_template"].as_str().map(|s| s.to_string()),
            };
            let ingress = ingresses::new_ingress(state, ns, &ingress_req)
                .await
                .map_err(|e| format!("{e}"))?;
            check_ingress_policy(state, &ingress).await.map_err(|e| {
                format!(
                    "The application's Ingress breaks the guardrails, so nothing was created. {e}"
                )
            })?;
            Some((ingress_req, ingress))
        }
        None => None,
    };

    let result = applications::create(
        State(state.clone()),
        axum::extract::Path(ns.to_string()),
        Json(req),
    )
    .await
    .map_err(|e| format!("{e}"))?;

    // The plugins ran on the starter Deployment, if there is one.
    let (_status, Json(created)) = result;
    let (detail, plugin_events) = (created.application, created.plugin_events);
    let text = serde_json::to_string_pretty(&detail).map_err(|e| e.to_string())?;
    let text = with_plugin_output(text, &plugin_events);

    // The application exists now: a failed Ingress fails the call, saying so.
    if let Some((ingress_req, ingress)) = ingress {
        if let Err(e) = ingresses::create_ingress(state, ns, &ingress_req, &ingress).await {
            return Err(format!(
                "Application '{name}' was created in namespace '{ns}', but its Ingress wasn't: \
                 {e}\nDon't call create_application again: fix the cause, then create the \
                 Ingress with create_ingress.\n\n{text}"
            ));
        }
    }

    Ok(text)
}

async fn tool_configure_gitops(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("namespace is required")?;
    let name = args["deployment_name"]
        .as_str()
        .ok_or("deployment_name is required")?;
    let repo_url = args["repo_url"].as_str().ok_or("repo_url is required")?;
    let oci_repository = args["oci_repository"]
        .as_str()
        .map(|s| s.to_string())
        .or_else(|| {
            state
                .registry_public_url
                .as_ref()
                .map(|base| format!("{base}/{name}"))
        })
        .ok_or("oci_repository is required (no internal registry configured)")?;

    let req = gitops::GitOpsConfigRequest {
        repo_url: repo_url.to_string(),
        branch: args["branch"].as_str().map(|s| s.to_string()),
        token_secret: args["token_secret"].as_str().map(|s| s.to_string()),
        token: args["token"].as_str().map(|s| s.to_string()),
        git_auth_user: args["git_auth_user"].as_str().map(|s| s.to_string()),
        dockerfile_path: args["dockerfile_path"].as_str().map(|s| s.to_string()),
        docker_context: args["docker_context"].as_str().map(|s| s.to_string()),
        oci_repository: Some(oci_repository),
        ecr_repository: None,
        include_paths: None,
        exclude_paths: None,
        poll_interval_seconds: args["poll_interval_seconds"].as_i64(),
        webhook_enabled: args["webhook_enabled"].as_bool(),
        webhook_secret: args["webhook_secret"].as_str().map(|s| s.to_string()),
    };

    let result = gitops::set_config(
        State(state.clone()),
        axum::extract::Path((ns.to_string(), name.to_string())),
        Json(req),
    )
    .await
    .map_err(|e| format!("{e}"))?;

    serde_json::to_string_pretty(&result.0).map_err(|e| e.to_string())
}

async fn tool_trigger_gitops_build(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("namespace is required")?;
    let name = args["name"].as_str().ok_or("name is required")?;

    let result = gitops::trigger_build(
        State(state.clone()),
        axum::extract::Path((ns.to_string(), name.to_string())),
    )
    .await
    .map_err(|e| format!("{e}"))?;

    serde_json::to_string_pretty(&result.0).map_err(|e| e.to_string())
}

async fn tool_create_ingress(state: &AppState, args: &serde_json::Value) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("namespace is required")?;
    let name = args["name"].as_str().ok_or("name is required")?;
    let service_name = args["service_name"]
        .as_str()
        .ok_or("service_name is required")?;
    let service_port = args["service_port"].as_i64().unwrap_or(80) as i32;
    let path = args["path"].as_str().unwrap_or("/").to_string();
    let path_type = args["path_type"].as_str().map(|s| s.to_string());
    let host = args["host"].as_str().map(|s| s.to_string());
    let ingress_class = args["ingress_class"].as_str().map(|s| s.to_string());
    let template = args["template"].as_str().map(|s| s.to_string());
    let annotations: Option<std::collections::BTreeMap<String, String>> = args
        .get("annotations")
        .and_then(|v| serde_json::from_value(v.clone()).ok());

    let req = ingresses::CreateIngressRequest {
        name: name.to_string(),
        host,
        paths: vec![ingresses::IngressPathInput {
            path,
            path_type,
            service_name: service_name.to_string(),
            service_port,
        }],
        ingress_class,
        annotations,
        tls: None,
        template,
    };

    // Checked with the template's annotations merged in, before the backend
    // Service is created, so a refused Ingress leaves nothing behind.
    let ingress = ingresses::new_ingress(state, ns, &req)
        .await
        .map_err(|e| format!("{e}"))?;
    check_ingress_policy(state, &ingress).await?;
    let detail = ingresses::create_ingress(state, ns, &req, &ingress)
        .await
        .map_err(|e| format!("{e}"))?;
    serde_json::to_string_pretty(&detail).map_err(|e| e.to_string())
}

async fn tool_update_ingress(state: &AppState, args: &serde_json::Value) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("namespace is required")?;
    let name = args["name"].as_str().ok_or("name is required")?;
    let service_name = args["service_name"]
        .as_str()
        .ok_or("service_name is required")?;
    let service_port = args["service_port"].as_i64().unwrap_or(80) as i32;
    let path = args["path"].as_str().unwrap_or("/").to_string();
    let path_type = args["path_type"].as_str().map(|s| s.to_string());
    let host = args["host"].as_str().map(|s| s.to_string());
    let ingress_class = args["ingress_class"].as_str().map(|s| s.to_string());
    let annotations: Option<std::collections::BTreeMap<String, String>> = args
        .get("annotations")
        .and_then(|v| serde_json::from_value(v.clone()).ok());

    let req = ingresses::CreateIngressRequest {
        name: name.to_string(),
        host,
        paths: vec![ingresses::IngressPathInput {
            path,
            path_type,
            service_name: service_name.to_string(),
            service_port,
        }],
        ingress_class,
        annotations,
        tls: None,
        template: None,
    };

    // The whole Ingress as it will be written is checked, as mcp-k8s checks
    // an update's dry-run result.
    let ingress = ingresses::updated_ingress(state, ns, name, &req)
        .await
        .map_err(|e| format!("{e}"))?;
    check_ingress_policy(state, &ingress).await?;
    let detail = ingresses::replace_ingress(state, ns, name, &req, &ingress)
        .await
        .map_err(|e| format!("{e}"))?;
    serde_json::to_string_pretty(&detail).map_err(|e| e.to_string())
}

/// Check an Ingress one of deckwatch's own ingress tools is about to write
/// against the workload policy of the guardrail settings, as mcp-k8s's own
/// ingress tools check theirs: deckwatch builds these Ingresses itself, so
/// mcp-k8s never sees them.
async fn check_ingress_policy(
    state: &AppState,
    ingress: &k8s_openapi::api::networking::v1::Ingress,
) -> Result<(), String> {
    let perms = current_mcp_permissions(state).await;
    mcp_guardrails::check_ingress(perms.workload_policy(), ingress)
}

/// [`check_ingress_policy`] for an ingress template's annotations: every
/// Ingress created from the template, through any path, carries them.
async fn check_ingress_template_policy(
    state: &AppState,
    annotations: &std::collections::BTreeMap<String, String>,
) -> Result<(), String> {
    let perms = current_mcp_permissions(state).await;
    mcp_guardrails::check_ingress_template(perms.workload_policy(), annotations)
}

async fn tool_list_ingress_templates(state: &AppState) -> Result<String, String> {
    let s = settings::load_settings_from_db(state).await;
    serde_json::to_string_pretty(&s.ingress_templates).map_err(|e| e.to_string())
}

async fn tool_create_ingress_template(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let name = args["name"].as_str().ok_or("name is required")?;
    let ingress_class = args["ingress_class"].as_str().map(|s| s.to_string());
    let annotations: std::collections::BTreeMap<String, String> = args
        .get("annotations")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let is_default = args["is_default"].as_bool().unwrap_or(false);

    let mut s = settings::load_settings_from_db(state).await;
    if s.ingress_templates.iter().any(|t| t.name == name) {
        return Err(format!("ingress template '{name}' already exists"));
    }
    check_ingress_template_policy(state, &annotations).await?;

    if is_default {
        for t in &mut s.ingress_templates {
            t.is_default = false;
        }
    }

    s.ingress_templates.push(settings::IngressTemplate {
        name: name.to_string(),
        ingress_class,
        annotations,
        is_default,
    });

    settings::upsert_settings_to_db_pub(&state.db, &s)
        .await
        .map_err(|e| format!("{e}"))?;

    serde_json::to_string_pretty(s.ingress_templates.last().unwrap()).map_err(|e| e.to_string())
}

async fn tool_update_ingress_template(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let name = args["name"].as_str().ok_or("name is required")?;

    let mut s = settings::load_settings_from_db(state).await;
    let tmpl = s
        .ingress_templates
        .iter_mut()
        .find(|t| t.name == name)
        .ok_or_else(|| format!("ingress template '{name}' not found"))?;

    if let Some(ic) = args["ingress_class"].as_str() {
        tmpl.ingress_class = Some(ic.to_string());
    }
    if let Some(anns) = args.get("annotations").and_then(|v| {
        serde_json::from_value::<std::collections::BTreeMap<String, String>>(v.clone()).ok()
    }) {
        tmpl.annotations = anns;
    }
    // The template as it will be saved, as an update of an Ingress is
    // checked: one that already holds what the policy refuses can't be
    // changed (or made the default) until that's gone.
    let annotations = tmpl.annotations.clone();
    check_ingress_template_policy(state, &annotations).await?;
    if let Some(d) = args["is_default"].as_bool() {
        if d {
            let target_name = name.to_string();
            for t in &mut s.ingress_templates {
                t.is_default = t.name == target_name;
            }
        } else {
            let tmpl = s
                .ingress_templates
                .iter_mut()
                .find(|t| t.name == name)
                .unwrap();
            tmpl.is_default = false;
        }
    }

    settings::upsert_settings_to_db_pub(&state.db, &s)
        .await
        .map_err(|e| format!("{e}"))?;

    let updated = s.ingress_templates.iter().find(|t| t.name == name).unwrap();
    serde_json::to_string_pretty(updated).map_err(|e| e.to_string())
}

async fn tool_delete_ingress_template(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let name = args["name"].as_str().ok_or("name is required")?;

    let mut s = settings::load_settings_from_db(state).await;
    let before = s.ingress_templates.len();
    s.ingress_templates.retain(|t| t.name != name);
    if s.ingress_templates.len() == before {
        return Err(format!("ingress template '{name}' not found"));
    }

    settings::upsert_settings_to_db_pub(&state.db, &s)
        .await
        .map_err(|e| format!("{e}"))?;

    Ok(format!("deleted ingress template '{name}'"))
}

async fn tool_list_builds(state: &AppState, args: &serde_json::Value) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("namespace is required")?;
    let name = args["deployment_name"]
        .as_str()
        .ok_or("deployment_name is required")?;

    let _ = state.deployments_api(ns).map_err(|e| e.to_string())?;

    let app_id = format!("{ns}/{name}");
    let rows = builds::Entity::find()
        .filter(builds::Column::ApplicationId.eq(&app_id))
        .order_by_desc(builds::Column::CreatedAt)
        .limit(20)
        .all(&state.db)
        .await
        .map_err(|e| format!("db error: {e}"))?;

    let build_list: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|row| {
            serde_json::json!({
                "job_name": row.job_name,
                "commit_sha": row.commit_sha,
                "image_tag": row.image_tag,
                "status": row.status,
                "started_at": row.started_at.map(|t| t.to_string()),
                "completed_at": row.completed_at.map(|t| t.to_string()),
                "error_message": row.error_message,
                "build_log": row.build_log,
            })
        })
        .collect();

    serde_json::to_string_pretty(&serde_json::json!({ "builds": build_list }))
        .map_err(|e| e.to_string())
}

async fn tool_get_build_log(state: &AppState, args: &serde_json::Value) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("namespace is required")?;
    let name = args["deployment_name"]
        .as_str()
        .ok_or("deployment_name is required")?;
    let job_name = args["job_name"].as_str().ok_or("job_name is required")?;

    let _ = state.deployments_api(ns).map_err(|e| e.to_string())?;

    let app_id = format!("{ns}/{name}");
    let row = builds::Entity::find()
        .filter(builds::Column::ApplicationId.eq(&app_id))
        .filter(builds::Column::JobName.eq(job_name))
        .one(&state.db)
        .await
        .map_err(|e| format!("db error: {e}"))?;

    match row {
        Some(b) => {
            let result = serde_json::json!({
                "job_name": b.job_name,
                "commit_sha": b.commit_sha,
                "status": b.status,
                "error_message": b.error_message,
                "build_log": b.build_log,
            });
            serde_json::to_string_pretty(&result).map_err(|e| e.to_string())
        }
        None => Err(format!(
            "no build found for job '{job_name}' in {ns}/{name}"
        )),
    }
}

async fn tool_watch_build(state: &AppState, args: &serde_json::Value) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("namespace is required")?;
    let name = args["deployment_name"]
        .as_str()
        .ok_or("deployment_name is required")?;

    let _ = state.deployments_api(ns).map_err(|e| e.to_string())?;

    let app_id = format!("{ns}/{name}");

    // Resolve the job_name to watch: use the caller-supplied value, or fall
    // back to the most recent build job recorded on the gitops_configs row.
    let job_name: String = if let Some(j) = args["job_name"].as_str() {
        j.to_string()
    } else {
        let config_row = gitops_configs::Entity::find()
            .filter(gitops_configs::Column::ApplicationId.eq(&app_id))
            .one(&state.db)
            .await
            .map_err(|e| format!("db error: {e}"))?;

        match config_row {
            Some(row) => row
                .last_build_job
                .ok_or_else(|| format!("no build has been triggered for {ns}/{name}"))?,
            None => return Err(format!("GitOps is not configured for {ns}/{name}")),
        }
    };

    const TIMEOUT_SECS: u64 = 600;
    const POLL_INTERVAL_SECS: u64 = 4;

    let start = tokio::time::Instant::now();
    let timeout = tokio::time::Duration::from_secs(TIMEOUT_SECS);
    let poll_interval = tokio::time::Duration::from_secs(POLL_INTERVAL_SECS);

    loop {
        let build_row = builds::Entity::find()
            .filter(builds::Column::ApplicationId.eq(&app_id))
            .filter(builds::Column::JobName.eq(&job_name))
            .one(&state.db)
            .await
            .map_err(|e| format!("db error: {e}"))?;

        if let Some(row) = build_row {
            if row.status == "success"
                || row.status == "failed"
                || row.status == crate::watcher::BUILD_STATUS_SUPERSEDED
            {
                let result = serde_json::json!({
                    "job_name": row.job_name,
                    "commit_sha": row.commit_sha,
                    "status": row.status,
                    "started_at": row.started_at.map(|t| t.to_string()),
                    "completed_at": row.completed_at.map(|t| t.to_string()),
                    "error_message": row.error_message,
                    "build_log": row.build_log,
                });
                return serde_json::to_string_pretty(&result).map_err(|e| e.to_string());
            }
        }

        if start.elapsed() >= timeout {
            return Err(format!(
                "timed out after {TIMEOUT_SECS}s waiting for build '{job_name}' to complete"
            ));
        }

        tokio::time::sleep(poll_interval).await;
    }
}

async fn tool_generate_local_build(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("namespace is required")?;
    let name = args["deployment_name"]
        .as_str()
        .ok_or("deployment_name is required")?;
    let platform = args["platform"].as_str().unwrap_or("linux/amd64");
    let local_context = args["local_context"].as_str().unwrap_or(".");
    let no_push = args["no_push"].as_bool().unwrap_or(true);

    let _ = state.deployments_api(ns).map_err(|e| e.to_string())?;

    let app_id = format!("{ns}/{name}");
    let config = gitops_configs::Entity::find()
        .filter(gitops_configs::Column::ApplicationId.eq(&app_id))
        .one(&state.db)
        .await
        .map_err(|e| format!("db error: {e}"))?
        .ok_or_else(|| format!("no gitops config found for {ns}/{name}"))?;

    let settings_data = settings::load_settings_from_db(state).await;
    let bs = &settings_data.build_settings;

    let dockerfile = &config.dockerfile_path;
    let context = &config.docker_context;

    // The stored GitOps fields are written by whoever configures GitOps for
    // the deployment, so every argument is shell-quoted (crate::local_build).
    let command = crate::local_build::LocalBuild {
        platform,
        local_context,
        docker_context: context,
        dockerfile_path: dockerfile,
        oci_repository: &config.oci_repository,
        no_push,
        settings: bs,
    }
    .command();

    let result = serde_json::json!({
        "command": command.shell,
        "argv": command.argv,
        "kaniko_image": bs.kaniko_image,
        "platform": platform,
        "dockerfile": dockerfile,
        "docker_context": context,
        "local_context": local_context,
        "no_push": no_push,
        "notes": [
            "Run this command from your local repo root to reproduce the Kaniko build locally.",
            "Every argument is shell-quoted, so values are passed literally (a leading ~/ in local_context still expands). argv has the same arguments for running without a shell.",
            "The --no-push flag prevents pushing to the registry (safe for local testing).",
            "To test arm64: change --platform to linux/arm64".to_string(),
            format!("Kaniko image: {} (from deckwatch build settings)", bs.kaniko_image),
        ]
    });

    serde_json::to_string_pretty(&result).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Prometheus monitoring tools
// ---------------------------------------------------------------------------

async fn tool_get_monitoring(state: &AppState, args: &serde_json::Value) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("namespace is required")?;
    let name = args["deployment_name"]
        .as_str()
        .ok_or("deployment_name is required")?;

    let response = monitoring::get(
        axum::extract::State(state.clone()),
        axum::extract::Path((ns.to_string(), name.to_string())),
    )
    .await
    .map_err(|e| format!("{e}"))?;

    serde_json::to_string_pretty(&response.1 .0).map_err(|e| e.to_string())
}

async fn tool_enable_monitoring(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("namespace is required")?;
    let name = args["deployment_name"]
        .as_str()
        .ok_or("deployment_name is required")?;

    let req = monitoring::MonitorConfigRequest {
        enabled: true,
        port: args["port"].as_str().map(|s| s.to_string()),
        path: args["path"].as_str().map(|s| s.to_string()),
        interval: args["interval"].as_str().map(|s| s.to_string()),
    };

    let response = monitoring::upsert(
        axum::extract::State(state.clone()),
        axum::extract::Path((ns.to_string(), name.to_string())),
        axum::Json(req),
    )
    .await
    .map_err(|e| format!("{e}"))?;

    serde_json::to_string_pretty(&response.1 .0).map_err(|e| e.to_string())
}

async fn tool_disable_monitoring(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("namespace is required")?;
    let name = args["deployment_name"]
        .as_str()
        .ok_or("deployment_name is required")?;

    monitoring::delete(
        axum::extract::State(state.clone()),
        axum::extract::Path((ns.to_string(), name.to_string())),
    )
    .await
    .map_err(|e| format!("{e}"))?;

    Ok(serde_json::json!({
        "enabled": false,
        "namespace": ns,
        "deployment_name": name,
        "status": "monitoring disabled"
    })
    .to_string())
}

// ---------------------------------------------------------------------------
// Plugin management tools
// ---------------------------------------------------------------------------

/// Identity of the WASM binary currently loaded for a plugin: self-reported
/// `version` plus the `sha256`, size and load time of the bytes in memory.
/// All values are `null` when the plugin is not loaded.
fn loaded_binary_fields(
    lp: Option<&crate::plugins::LoadedPlugin>,
) -> serde_json::Map<String, serde_json::Value> {
    use serde_json::Value;
    let mut m = serde_json::Map::new();
    m.insert(
        "version".into(),
        lp.map_or(Value::Null, |p| p.metadata.version.clone().into()),
    );
    m.insert(
        "sha256".into(),
        lp.map_or(Value::Null, |p| p.sha256.clone().into()),
    );
    m.insert(
        "wasm_size_bytes".into(),
        lp.map_or(Value::Null, |p| p.wasm_bytes.len().into()),
    );
    m.insert(
        "loaded_at".into(),
        lp.map_or(Value::Null, |p| p.loaded_at.clone().into()),
    );
    m
}

async fn tool_list_plugins(state: &AppState) -> Result<String, String> {
    let s = settings::load_settings_from_db(state).await;
    let loaded = state.plugins.read().await;
    let loaded_by_name: std::collections::HashMap<&str, &crate::plugins::LoadedPlugin> =
        loaded.iter().map(|p| (p.name.as_str(), p)).collect();

    let list: Vec<serde_json::Value> = s
        .plugins
        .iter()
        .map(|cfg| {
            let source_summary = match &cfg.source {
                settings::PluginSource::Github {
                    repo,
                    git_ref,
                    path,
                    use_release,
                } => {
                    if *use_release {
                        format!("github release: {repo}@{git_ref} → {path}")
                    } else {
                        format!("github raw: {repo}@{git_ref} → {path}")
                    }
                }
                settings::PluginSource::Url { url } => format!("url: {url}"),
                settings::PluginSource::Upload { filename } => {
                    format!("upload: {filename}")
                }
            };
            let lp = loaded_by_name.get(cfg.name.as_str()).copied();
            let mut entry = serde_json::json!({
                "name": cfg.name,
                "enabled": cfg.enabled,
                "loaded": lp.is_some(),
                "source": source_summary,
                "token_secret": cfg.token_secret,
            });
            if let Some(obj) = entry.as_object_mut() {
                obj.extend(loaded_binary_fields(lp));
            }
            entry
        })
        .collect();

    let summary = serde_json::json!({
        "configured": s.plugins.len(),
        "loaded": loaded.len(),
        "plugins": list,
    });
    serde_json::to_string_pretty(&summary).map_err(|e| e.to_string())
}

async fn tool_enable_plugin(state: &AppState, args: &serde_json::Value) -> Result<String, String> {
    let name = args["name"].as_str().ok_or("name is required")?;

    let mut s = settings::load_settings_from_db(state).await;
    let cfg = s
        .plugins
        .iter_mut()
        .find(|p| p.name == name)
        .ok_or_else(|| format!("plugin '{name}' not found in settings"))?;

    if cfg.enabled {
        return Ok(format!("plugin '{name}' is already enabled"));
    }
    cfg.enabled = true;
    let enabled_cfg = cfg.clone();

    settings::upsert_settings_to_db_pub(&state.db, &s)
        .await
        .map_err(|e| format!("failed to save settings: {e}"))?;

    // Load the plugin now, so the result says whether it works: fetch,
    // checksum, metadata() and version-check problems come back as events.
    // Other loaded plugins are left alone.
    let snap = settings::plugin_fetch_settings(state, vec![enabled_cfg.clone()]).await;
    let reloaded = crate::plugins::fetch_plugins(&snap, state).await;
    let loaded = !reloaded.is_empty();
    // A disable or change that landed while it loaded wins.
    let installed = crate::plugins::install_reload(
        state,
        crate::plugins::ReloadedFrom::One(&enabled_cfg),
        reloaded,
    )
    .await;
    tracing::info!(
        plugin = name,
        loaded,
        installed,
        "plugin loaded after enable"
    );
    let events = state.plugin_telemetry.last_load(name).unwrap_or_default();

    let text = serde_json::json!({
        "name": name,
        "enabled": true,
        "loaded": loaded && installed,
        "status": if !installed {
            "enabled, but its settings changed while it loaded, so this load was dropped"
        } else if loaded {
            "enabled and loaded"
        } else {
            "enabled, but the plugin failed to load; see the plugin events below"
        },
    })
    .to_string();
    Ok(with_plugin_output(text, &events))
}

async fn tool_disable_plugin(state: &AppState, args: &serde_json::Value) -> Result<String, String> {
    let name = args["name"].as_str().ok_or("name is required")?;

    let mut s = settings::load_settings_from_db(state).await;
    let cfg = s
        .plugins
        .iter_mut()
        .find(|p| p.name == name)
        .ok_or_else(|| format!("plugin '{name}' not found in settings"))?;

    if !cfg.enabled {
        return Ok(format!("plugin '{name}' is already disabled"));
    }
    cfg.enabled = false;

    settings::upsert_settings_to_db_pub(&state.db, &s)
        .await
        .map_err(|e| format!("failed to save settings: {e}"))?;

    // Remove from the in-memory set immediately so the next deployment
    // doesn't run this plugin even before the next startup.
    {
        let mut loaded = state.plugins.write().await;
        loaded.retain(|p| p.name != name);
        state
            .plugin_telemetry
            .keep_plugins(crate::plugins::enabled_plugin_names(&s));
    }
    // Clearing fingerprints forces a fresh reconcile on the next cycle so
    // resources injected by this plugin are no longer applied.
    state.plugin_patch_fingerprints.lock().await.clear();

    Ok(serde_json::json!({
        "name": name,
        "enabled": false,
        "status": "disabled and unloaded from memory"
    })
    .to_string())
}

async fn tool_update_plugin_config(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let name = args["name"].as_str().ok_or("name is required")?;

    let mut s = settings::load_settings_from_db(state).await;
    let cfg = s
        .plugins
        .iter_mut()
        .find(|p| p.name == name)
        .ok_or_else(|| format!("plugin '{name}' not found in settings"))?;

    let mut changed = false;

    if let Some(config_val) = args.get("config").filter(|v| !v.is_null()) {
        let entries = config_val
            .as_object()
            .ok_or("invalid config: expected an object of key → value")?;
        let schema: Vec<crate::plugins::ConfigField> = {
            let loaded = state.plugins.read().await;
            loaded
                .iter()
                .find(|p| p.name == name)
                .map(|p| p.metadata.config_schema.clone())
                .unwrap_or_default()
        };
        // Resolve every entry before applying any, so a bad value can't leave
        // the config half-updated. None = remove the key.
        let mut resolved: Vec<(String, Option<String>)> = Vec::with_capacity(entries.len());
        for (key, value) in entries {
            let is_key_value = schema.iter().any(|f| {
                f.key == *key && f.field_type == crate::plugins::ConfigFieldType::KeyValue
            });
            let stored = match value {
                serde_json::Value::Null => None,
                serde_json::Value::String(s) => Some(s.clone()),
                serde_json::Value::Object(_) if is_key_value => Some(value.to_string()),
                _ if is_key_value => {
                    return Err(format!(
                        "invalid config: {key} takes a JSON object of string values"
                    ))
                }
                _ => return Err(format!("invalid config: value for {key} must be a string")),
            };
            if let (true, Some(raw)) = (is_key_value, &stored) {
                crate::plugins::validate_key_value_field(raw)
                    .map_err(|e| format!("invalid config: {key}: {e}"))?;
            }
            resolved.push((key.clone(), stored));
        }
        for (key, stored) in resolved {
            match stored {
                Some(v) => {
                    cfg.config.insert(key, v);
                }
                None => {
                    cfg.config.remove(&key);
                }
            }
        }
        changed = true;
    }

    if let Some(keys_val) = args.get("inherit_env_keys").filter(|v| !v.is_null()) {
        cfg.inherit_env_keys = serde_json::from_value(keys_val.clone())
            .map_err(|e| format!("invalid inherit_env_keys: {e}"))?;
        changed = true;
    }

    if let Some(file_keys_val) = args.get("inherit_env_file_keys").filter(|v| !v.is_null()) {
        cfg.inherit_env_file_keys = serde_json::from_value(file_keys_val.clone())
            .map_err(|e| format!("invalid inherit_env_file_keys: {e}"))?;
        changed = true;
    }

    if let Some(hosts_val) = args.get("allowed_hosts").filter(|v| !v.is_null()) {
        cfg.allowed_hosts = serde_json::from_value(hosts_val.clone())
            .map_err(|e| format!("invalid allowed_hosts: {e}"))?;
        changed = true;
    }

    if !changed {
        return Ok(format!(
            "plugin '{name}' — no fields supplied, nothing changed"
        ));
    }

    settings::upsert_settings_to_db_pub(&state.db, &s)
        .await
        .map_err(|e| format!("failed to save settings: {e}"))?;

    // Reload the plugin with updated config in the background, unless the
    // plugin settings change again meanwhile.
    if s.plugins.iter().any(|p| p.name == name && p.enabled) {
        let state_clone = state.clone();
        let plugins_cfg = s.plugins.clone();
        tokio::spawn(async move {
            let snap = settings::plugin_fetch_settings(&state_clone, plugins_cfg.clone()).await;
            let loaded = crate::plugins::fetch_plugins(&snap, &state_clone).await;
            tracing::info!(count = loaded.len(), "plugins reloaded after config update");
            crate::plugins::install_reload(
                &state_clone,
                crate::plugins::ReloadedFrom::All(&plugins_cfg),
                loaded,
            )
            .await;
        });
    }

    let updated = s.plugins.iter().find(|p| p.name == name).unwrap();
    serde_json::to_string_pretty(&serde_json::json!({
        "name": updated.name,
        "enabled": updated.enabled,
        "config_keys": updated.config.keys().collect::<Vec<_>>(),
        "inherit_env_keys": updated.inherit_env_keys,
        "inherit_env_file_keys": updated.inherit_env_file_keys,
        "allowed_hosts": updated.allowed_hosts,
        "status": "updated — plugin reloading in background"
    }))
    .map_err(|e| e.to_string())
}

async fn tool_get_plugin_config(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let name = args["name"].as_str().ok_or("name is required")?;

    let s = settings::load_settings_from_db(state).await;
    let cfg = s
        .plugins
        .iter()
        .find(|p| p.name == name)
        .ok_or_else(|| format!("plugin '{name}' not found in settings"))?;

    // Check whether the plugin is currently loaded in memory.
    let loaded_guard = state.plugins.read().await;
    let loaded_plugin = loaded_guard.iter().find(|p| p.name == name);

    let status = if !cfg.enabled {
        "disabled"
    } else if loaded_plugin.is_some() {
        "loaded"
    } else {
        "not loaded"
    };

    // Build the config field list by merging the schema (from the loaded
    // plugin's metadata) with the persisted values in settings.
    let schema_fields: &[crate::plugins::ConfigField] = loaded_plugin
        .map(|lp| lp.metadata.config_schema.as_slice())
        .unwrap_or(&[]);

    let mut config_entries: Vec<serde_json::Value> = Vec::new();
    let mut schema_keys: std::collections::HashSet<&str> = std::collections::HashSet::new();

    for field in schema_fields {
        schema_keys.insert(field.key.as_str());
        let is_secret = field.field_type == crate::plugins::ConfigFieldType::Secret;
        let raw_value = cfg.config.get(&field.key);
        let value: serde_json::Value = match (is_secret, raw_value) {
            // Secret with a value set — mask it.
            (true, Some(_)) => serde_json::Value::String("***".to_string()),
            // Secret not yet configured.
            (true, None) => serde_json::Value::Null,
            // Non-secret with a value.
            (false, Some(v)) => serde_json::Value::String(v.clone()),
            // Non-secret not yet configured.
            (false, None) => serde_json::Value::Null,
        };
        config_entries.push(serde_json::json!({
            "key": field.key,
            "label": field.label,
            "description": field.description,
            "field_type": field.field_type,
            "value": value,
            "is_secret": is_secret,
        }));
    }

    // Append any config keys that exist in settings but were not declared in
    // the schema (e.g. keys added manually before the plugin published a schema,
    // or internal keys like CURRENT_TIMESTAMP that plugins read internally).
    // Undeclared keys are where operators put cloud credentials by hand
    // (see `PluginConfig::config`), so treat them as secret: report that a
    // value is set without revealing it.
    for (key, val) in &cfg.config {
        if !schema_keys.contains(key.as_str()) {
            let value = if val.is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::Value::String("***".to_string())
            };
            config_entries.push(serde_json::json!({
                "key": key,
                "label": key,
                "description": "",
                "field_type": "string",
                "value": value,
                "is_secret": true,
            }));
        }
    }

    let mut result = serde_json::json!({
        "name": cfg.name,
        "enabled": cfg.enabled,
        "status": status,
        "allowed_hosts": cfg.allowed_hosts,
        "inherit_env_keys": cfg.inherit_env_keys,
        "config": config_entries,
        "config_schema_fields": schema_fields.len(),
    });
    if let Some(obj) = result.as_object_mut() {
        obj.extend(loaded_binary_fields(loaded_plugin));
    }

    serde_json::to_string_pretty(&result).map_err(|e| e.to_string())
}

/// MCP `validate_plugin`: fetch caller-chosen WASM and dry-run its
/// `apply()`. Whoever can call it chooses the code, so the run gets only the
/// caller's own `config` and test context: no git token (the download is
/// anonymous), no `allowed_hosts` (no network access), and nothing from
/// deckwatch's environment or files. The result names the env vars the
/// plugin would set but never carries their values.
///
/// The schema check refuses the arguments that would grant more before this
/// runs (`mcp_schema::refusal_reason`); they are refused here again, and
/// never passed on.
async fn tool_validate_plugin(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let refused = args.as_object().and_then(|obj| {
        obj.keys()
            .find_map(|key| Some((key, mcp_schema::refusal_reason("validate_plugin", key)?)))
    });
    if let Some((key, why)) = refused {
        return Err(format!("validate_plugin refuses `{key}`: {why}"));
    }

    // Parse the source from args — same JSON shape as DeckwatchSettings.plugins[].source.
    let source: settings::PluginSource = serde_json::from_value(args["source"].clone())
        .map_err(|e| format!("invalid source: {e}"))?;
    if matches!(source, settings::PluginSource::Upload { .. }) {
        return Err(
            "invalid source: validate_plugin fetches from a GitHub repository or a URL \
             (type github or url)"
                .to_string(),
        );
    }

    let cfg = settings::PluginConfig {
        name: "__validate__".to_string(),
        enabled: true,
        source,
        token_secret: None,
        allowed_hosts: Vec::new(),
        config: args
            .get("config")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default(),
        inherit_env_keys: Vec::new(),
        inherit_env_file_keys: Default::default(),
        // Validation runs do not enforce a checksum — the caller is explicitly
        // testing an arbitrary source before committing it to settings.
        sha256: None,
        mcp_tuning: Default::default(),
    };

    let test_ctx = crate::plugins::PluginContext {
        namespace: args["test_namespace"]
            .as_str()
            .unwrap_or("default")
            .to_string(),
        deployment_name: args["test_deployment"]
            .as_str()
            .unwrap_or("test-deployment")
            .to_string(),
        annotations: args
            .get("test_annotations")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default(),
        labels: args
            .get("test_labels")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default(),
        plugin_outputs: Default::default(),
        provisioned_resources: Default::default(),
        trace_context: None,
    };

    let vr = crate::plugins::fetch_and_validate(&cfg, test_ctx, state).await;

    let result_summary = vr.result.as_ref().map(|r| {
        serde_json::json!({
            "env_vars": r.env_vars.iter().map(validated_env_var).collect::<Vec<_>>(),
            "sidecars": r.sidecars.iter().map(|s| serde_json::json!({
                "name": s.name,
                "image": s.image,
            })).collect::<Vec<_>>(),
            "kubernetes_resources": r.kubernetes_resources.iter().map(|r| serde_json::json!({
                "apiVersion": r["apiVersion"],
                "kind": r["kind"],
                "name": r["metadata"]["name"],
                "namespace": r["metadata"]["namespace"],
            })).collect::<Vec<_>>(),
        })
    });

    let output = serde_json::json!({
        "valid": vr.error.is_none(),
        "wasm_size_bytes": vr.wasm_size_bytes,
        "apply_export_found": vr.apply_export_found,
        "test_context": {
            "namespace": vr.test_context.namespace,
            "deployment_name": vr.test_context.deployment_name,
            "annotations": vr.test_context.annotations,
        },
        "result": result_summary,
        // Only the host-assigned code here: the message is plugin text and
        // goes in the fenced block below.
        "error": vr.error.as_ref().map(|_| failure_note(&vr.events)),
    });

    let text = serde_json::to_string_pretty(&output).map_err(|e| e.to_string())?;
    Ok(with_plugin_output(text, &vr.events))
}

/// How `validate_plugin` reports an env var the plugin would set: its name,
/// and the Secret or ConfigMap key a `value_from` points at. Never a plain
/// value: the plugin chose it, and it can be anything the plugin was given.
fn validated_env_var(e: &crate::plugins::EnvVarSpec) -> serde_json::Value {
    match &e.value_from {
        Some(vf) => {
            if let Some(skr) = &vf.secret_key_ref {
                serde_json::json!({ "name": e.name, "from_secret": skr.name, "key": skr.key })
            } else if let Some(cmkr) = &vf.config_map_key_ref {
                serde_json::json!({ "name": e.name, "from_configmap": cmkr.name, "key": cmkr.key })
            } else {
                serde_json::json!({ "name": e.name, "value_from": "(unknown source)" })
            }
        }
        None => serde_json::json!({ "name": e.name }),
    }
}

/// Append what plugins reported to a tool result, inside the untrusted-content
/// fence. Plugin text never goes into the JSON part of a result.
pub(super) fn with_plugin_output(
    text: String,
    events: &[crate::plugin_events::PluginEventReport],
) -> String {
    if events.is_empty() {
        return text;
    }
    format!(
        "{text}\n\nPlugin events ({}):\n{}",
        events.len(),
        crate::plugin_events::fence_for_llm(events)
    )
}

/// A one-line, host-written note naming the first error's code.
fn failure_note(events: &[crate::plugin_events::PluginEventReport]) -> String {
    let code = events
        .iter()
        .find(|r| {
            crate::plugin_events::effective_severity(r.event.severity)
                == crate::plugins::EventSeverity::Error
        })
        .map(|r| r.event.code.as_str())
        .unwrap_or(crate::plugin_events::codes::UNSPECIFIED);
    format!("plugin call failed ({code}); see the plugin events below")
}

/// The MCP error text for a failed handler call. A plugin failure carries
/// plugin text, so its events are fenced instead of quoted.
fn handler_error(e: crate::error::AppError) -> String {
    match e {
        crate::error::AppError::PluginFailed { events, .. } => {
            with_plugin_output(failure_note(&events), &events)
        }
        other => other.to_string(),
    }
}

// ── Plugin resource management tools ────────────────────────────────────────

async fn tool_list_application_resources(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("namespace is required")?;
    let app_name = args["application_name"]
        .as_str()
        .ok_or("application_name is required")?;

    let response = application_resources::list(
        State(state.clone()),
        axum::extract::Path((ns.to_string(), app_name.to_string())),
    )
    .await
    .map_err(|e| format!("{e}"))?;

    serde_json::to_string_pretty(&response.0).map_err(|e| e.to_string())
}

async fn tool_provision_resource(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("namespace is required")?;
    let app_name = args["application_name"]
        .as_str()
        .ok_or("application_name is required")?;
    let plugin_name = args["plugin_name"]
        .as_str()
        .ok_or("plugin_name is required")?;
    let resource_id = args["resource_id"]
        .as_str()
        .ok_or("resource_id is required")?;

    let fields: std::collections::HashMap<String, String> = args
        .get("fields")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();

    let req_body = application_resources::ProvisionRequest { fields };

    let result = application_resources::provision(
        State(state.clone()),
        axum::extract::Path((
            ns.to_string(),
            app_name.to_string(),
            plugin_name.to_string(),
            resource_id.to_string(),
        )),
        Some(Json(req_body)),
    )
    .await
    .map_err(handler_error)?;

    let (_status, Json(mut detail)) = result;
    let events = std::mem::take(&mut detail.plugin_events);
    let text = serde_json::to_string_pretty(&detail).map_err(|e| e.to_string())?;
    Ok(with_plugin_output(text, &events))
}

async fn tool_deprovision_resource(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("namespace is required")?;
    let app_name = args["application_name"]
        .as_str()
        .ok_or("application_name is required")?;
    let plugin_name = args["plugin_name"]
        .as_str()
        .ok_or("plugin_name is required")?;
    let resource_id = args["resource_id"]
        .as_str()
        .ok_or("resource_id is required")?;

    let response = application_resources::deprovision_resource(
        state,
        &application_resources::DeprovisionTarget {
            namespace: ns,
            application: app_name,
            plugin: plugin_name,
            resource_id,
        },
    )
    .await
    .map_err(handler_error)?;

    // The plugin's message is plugin text: it's in the fenced events (as an
    // `info` event), not in the JSON.
    let text = serde_json::json!({
        "status": "deprovisioned",
        "namespace": ns,
        "application_name": app_name,
        "plugin_name": plugin_name,
        "resource_id": resource_id,
        "plugin_message": if response.message.is_empty() {
            "none"
        } else {
            "see the plugin events below"
        },
        "kubernetes_resource_deletions": response.kubernetes_resource_deletions,
    })
    .to_string();
    Ok(with_plugin_output(text, &response.plugin_events))
}

async fn tool_refresh_resource(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("namespace is required")?;
    let app_name = args["application_name"]
        .as_str()
        .ok_or("application_name is required")?;
    let plugin_name = args["plugin_name"]
        .as_str()
        .ok_or("plugin_name is required")?;
    let resource_id = args["resource_id"]
        .as_str()
        .ok_or("resource_id is required")?;

    let Json(mut detail) = application_resources::refresh(
        State(state.clone()),
        axum::extract::Path((
            ns.to_string(),
            app_name.to_string(),
            plugin_name.to_string(),
            resource_id.to_string(),
        )),
    )
    .await
    .map_err(handler_error)?;

    let events = std::mem::take(&mut detail.plugin_events);
    let text = serde_json::to_string_pretty(&detail).map_err(|e| e.to_string())?;
    Ok(with_plugin_output(text, &events))
}

// ── mcp-k8s tools deckwatch intercepts ──

/// Hand a call of an intercepted tool to mcp-k8s. Inside
/// [`call_tool`], mcp-k8s reports into the running `ToolCall`.
async fn mcp_k8s_tool(
    state: &AppState,
    tool_name: &str,
    args: &serde_json::Value,
) -> Result<String, String> {
    let _ = DELEGATED.try_with(|delegated| delegated.set(true));
    let perms = current_mcp_permissions(state).await;
    mcp_k8s::mcp::handle_tool(&mcp_k8s_client(state, &perms), tool_name, args)
        .await
        .unwrap_or_else(|| Err(format!("unknown tool: {tool_name}")))
}

/// mcp-k8s's `create_deployment`, with deckwatch's plugin step when any
/// plugin is loaded (see `mcp_deployments`).
async fn tool_mcp_create_deployment(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    // The Deployment's own annotations can't set deckwatch's bookkeeping, as
    // through the REST API, with or without plugins.
    if let Some(annotations) = args.get("annotations").and_then(|a| a.as_object()) {
        super::deployments::check_bookkeeping(annotations.keys().map(String::as_str))?;
    }
    if state.plugins.read().await.is_empty() {
        return mcp_k8s_tool(state, "create_deployment", args).await;
    }
    let perms = current_mcp_permissions(state).await;
    mcp_deployments::create(state, &perms, args).await
}

async fn tool_mcp_update_deployment(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("namespace is required")?;
    let name = args["name"].as_str().ok_or("name is required")?;
    let service_account = args["service_account"].as_str().map(|s| s.to_string());

    // Determine whether any mcp-k8s-handled fields were provided.
    let has_other_updates = args.get("image").is_some()
        || args.get("replicas").is_some()
        || args.get("env").is_some()
        || args.get("env_from").is_some()
        || args.get("command").is_some()
        || args.get("args").is_some()
        || args.get("port").is_some()
        || args.get("ports").is_some()
        || args.get("resource_limits").is_some()
        || args.get("resource_requests").is_some()
        || args.get("liveness_probe").is_some()
        || args.get("readiness_probe").is_some()
        || args.get("startup_probe").is_some()
        || args.get("annotations").is_some()
        || args.get("pod_annotations").is_some();

    if service_account.is_none() && !has_other_updates {
        return Err(
            "At least one field must be provided: image, replicas, env, env_from, command, \
             args, port, ports, resource_limits, resource_requests, liveness_probe, \
             readiness_probe, startup_probe, annotations, pod_annotations, or service_account"
                .to_string(),
        );
    }
    check_update_annotations(state, ns, name, args).await?;

    // With plugins loaded, the update is one write with the plugins' changes
    // added: through mcp-k8s's checks, which take `service_account` as its
    // service_account_name, or, for a ServiceAccount alone, deckwatch's own
    // patch, as below.
    if !state.plugins.read().await.is_empty() {
        let perms = current_mcp_permissions(state).await;
        let update = match &service_account {
            Some(sa) if !has_other_updates => mcp_deployments::Update::ServiceAccount {
                namespace: ns,
                name,
                service_account: sa,
            },
            _ => mcp_deployments::Update::McpK8s(args),
        };
        return mcp_deployments::update(state, &perms, update).await;
    }

    let result = if has_other_updates {
        // Let mcp-k8s handle the standard fields; extra keys are ignored.
        Some(mcp_k8s_tool(state, "update_deployment", args).await?)
    } else {
        None
    };

    // Patch serviceAccountName if requested.
    if let Some(ref sa) = service_account {
        // deployments_api enforces the namespace allowlist; building the Api
        // directly let a service_account-only update reach any namespace.
        let api = state.deployments_api(ns).map_err(|e| e.to_string())?;
        let patch = serde_json::json!({
            "spec": { "template": { "spec": { "serviceAccountName": sa } } }
        });
        api.patch(
            name,
            &kube::api::PatchParams::default(),
            &kube::api::Patch::Merge(patch),
        )
        .await
        .map_err(|e| e.to_string())?;
    }

    Ok(result.unwrap_or_else(|| format!("Deployment {name} updated in namespace {ns}")))
}

/// `update_deployment`'s `annotations` (the Deployment's own) can't change
/// deckwatch's bookkeeping annotations, as through the REST API, with or
/// without plugins, before mcp-k8s runs. Naming one with the value it has
/// isn't a change, so the Deployment is read only when the call names one.
async fn check_update_annotations(
    state: &AppState,
    ns: &str,
    name: &str,
    args: &serde_json::Value,
) -> Result<(), String> {
    let Some(annotations) = args.get("annotations").and_then(|a| a.as_object()) else {
        return Ok(());
    };
    if !annotations
        .keys()
        .any(|key| super::deployments::is_bookkeeping_annotation(key))
    {
        return Ok(());
    }
    let api = state.deployments_api(ns).map_err(|e| e.to_string())?;
    let current = api.get(name).await.map_err(|e| e.to_string())?;
    // As mcp-k8s reads them: null removes a key, other scalars are strings.
    let changes: Vec<(&str, Option<String>)> = annotations
        .iter()
        .map(|(key, value)| {
            let value = match value {
                serde_json::Value::Null => None,
                serde_json::Value::String(value) => Some(value.clone()),
                other => Some(other.to_string()),
            };
            (key.as_str(), value)
        })
        .collect();
    super::deployments::check_bookkeeping_changes(
        current.metadata.annotations.as_ref(),
        changes.iter().map(|(key, value)| (*key, value.as_deref())),
    )
}

fn enhanced_update_deployment_tool_definition() -> serde_json::Value {
    serde_json::json!({
        "name": "update_deployment",
        "description": "Update (merge patch) an existing deployment. Supports changing image, replicas, env vars, readiness/liveness/startup probes, the Deployment's own annotations (no rollout), pod template annotations, and service account.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "namespace": { "type": "string", "description": "Kubernetes namespace" },
                "name": { "type": "string", "description": "Deployment name" },
                "image": { "type": "string", "description": "New container image (optional)" },
                "replicas": { "type": "integer", "description": "New replica count (optional)" },
                "env": {
                    "type": "object",
                    "description": "Environment variables as key-value string pairs (optional, replaces all env vars)",
                    "additionalProperties": { "type": "string" }
                },
                "env_from": {
                    "type": "array",
                    "description": "List of sources to populate env vars in bulk. Each item must have either 'secret_ref' or 'config_map_ref' set to the resource name.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "secret_ref": { "type": "string", "description": "Name of a Secret to load all keys as env vars" },
                            "config_map_ref": { "type": "string", "description": "Name of a ConfigMap to load all keys as env vars" }
                        }
                    }
                },
                "liveness_probe": {
                    "type": "object",
                    "description": "Liveness probe configuration (optional). If omitted, the existing probe is left unchanged.",
                    "properties": {
                        "probe_type": { "type": "string", "enum": ["httpGet", "exec", "tcpSocket"], "description": "Probe mechanism to use" },
                        "path": { "type": "string", "description": "HTTP path for httpGet probes (e.g. \"/healthz\")" },
                        "port": { "type": "integer", "description": "Port number for httpGet and tcpSocket probes (default: 80)" },
                        "command": { "type": "array", "items": { "type": "string" }, "description": "Command and args for exec probes" },
                        "initial_delay_seconds": { "type": "integer", "description": "Seconds to wait before the first probe (default: 0)" },
                        "period_seconds": { "type": "integer", "description": "How often to perform the probe in seconds (default: 10)" },
                        "timeout_seconds": { "type": "integer", "description": "Seconds after which the probe times out (default: 1)" },
                        "failure_threshold": { "type": "integer", "description": "Consecutive failures before the container is restarted (default: 3)" },
                        "success_threshold": { "type": "integer", "description": "Consecutive successes required after a failure (default: 1)" }
                    },
                    "required": ["probe_type"],
                    "additionalProperties": false
                },
                "readiness_probe": {
                    "type": "object",
                    "description": "Readiness probe configuration (optional). If omitted, the existing probe is left unchanged.",
                    "properties": {
                        "probe_type": { "type": "string", "enum": ["httpGet", "exec", "tcpSocket"], "description": "Probe mechanism to use" },
                        "path": { "type": "string", "description": "HTTP path for httpGet probes (e.g. \"/ready\")" },
                        "port": { "type": "integer", "description": "Port number for httpGet and tcpSocket probes (default: 80)" },
                        "command": { "type": "array", "items": { "type": "string" }, "description": "Command and args for exec probes" },
                        "initial_delay_seconds": { "type": "integer", "description": "Seconds to wait before the first probe (default: 0)" },
                        "period_seconds": { "type": "integer", "description": "How often to perform the probe in seconds (default: 10)" },
                        "timeout_seconds": { "type": "integer", "description": "Seconds after which the probe times out (default: 1)" },
                        "failure_threshold": { "type": "integer", "description": "Consecutive failures before the pod is removed from service (default: 3)" },
                        "success_threshold": { "type": "integer", "description": "Consecutive successes required after a failure (default: 1)" }
                    },
                    "required": ["probe_type"],
                    "additionalProperties": false
                },
                "startup_probe": {
                    "type": "object",
                    "description": "Startup probe configuration (optional). If omitted, the existing probe is left unchanged.",
                    "properties": {
                        "probe_type": { "type": "string", "enum": ["httpGet", "exec", "tcpSocket"], "description": "Probe mechanism to use" },
                        "path": { "type": "string", "description": "HTTP path for httpGet probes" },
                        "port": { "type": "integer", "description": "Port number for httpGet and tcpSocket probes (default: 80)" },
                        "command": { "type": "array", "items": { "type": "string" }, "description": "Command and args for exec probes" },
                        "initial_delay_seconds": { "type": "integer", "description": "Seconds to wait before the first probe (default: 0)" },
                        "period_seconds": { "type": "integer", "description": "How often to perform the probe in seconds (default: 10)" },
                        "timeout_seconds": { "type": "integer", "description": "Seconds after which the probe times out (default: 1)" },
                        "failure_threshold": { "type": "integer", "description": "Consecutive failures before liveness kicks in (default: 3)" },
                        "success_threshold": { "type": "integer", "description": "Consecutive successes required after a failure (default: 1)" }
                    },
                    "required": ["probe_type"],
                    "additionalProperties": false
                },
                "annotations": {
                    "type": "object",
                    "description": format!(
                        "Annotations on the Deployment itself (metadata.annotations), not on its pods. Merged into the existing ones: keys given are added or replaced, other keys are kept, and a null value removes that key. The pod template is untouched, so no pods are replaced. Plugins read these annotations to decide whether to act, and run in the same write, so this opts an existing Deployment in to a plugin. deckwatch's own bookkeeping annotations ({}) can't be changed. For the pods' annotations use pod_annotations",
                        super::deployments::bookkeeping_annotations_list()
                    ),
                    "additionalProperties": { "type": ["string", "null"] }
                },
                "pod_annotations": {
                    "type": "object",
                    "description": "Annotations on the pod template (spec.template.metadata.annotations), merged into the existing ones: keys given are added or replaced. This changes the pod template, so it rolls out new pods, like an image change. Plugins don't read them. For the Deployment's own annotations use annotations",
                    "additionalProperties": { "type": "string" }
                },
                "service_account": { "type": "string", "description": "Service account name to assign to the deployment's pod template (optional)" }
            },
            "required": ["namespace", "name"],
            "additionalProperties": false
        }
    })
}

// ── Application plugin association tools ────────────────────────────────────

async fn tool_associate_plugin(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("missing namespace")?;
    let app_name = args["application_name"]
        .as_str()
        .ok_or("missing application_name")?;
    let plugin_name = args["plugin_name"].as_str().ok_or("missing plugin_name")?;

    let app_id = format!("{ns}/{app_name}");

    // Verify application exists.
    apps_entity::Entity::find_by_id(&app_id)
        .one(&state.db)
        .await
        .map_err(|e| format!("database error: {e}"))?
        .ok_or_else(|| format!("application '{app_name}' not found in namespace '{ns}'"))?;

    // Verify plugin is loaded using case-insensitive name match (Bug 2).
    // Also capture the canonical plugin name as stored in settings.
    let canonical_name = {
        let plugins = state.plugins.read().await;
        plugins
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(plugin_name))
            .map(|p| p.name.clone())
            .ok_or_else(|| {
                format!("plugin '{plugin_name}' not loaded — add and enable it in Settings first")
            })?
    };

    // Bug 1: idempotency — check if the association already exists before
    // attempting an insert.  Use a case-insensitive comparison so that
    // "AWS" and "aws" are treated as the same plugin (Bug 2).
    let existing = application_plugins::Entity::find()
        .filter(application_plugins::Column::ApplicationId.eq(&app_id))
        .filter(
            Expr::expr(Func::lower(Expr::col(
                application_plugins::Column::PluginName,
            )))
            .eq(canonical_name.to_lowercase()),
        )
        .one(&state.db)
        .await
        .map_err(|e| format!("database error: {e}"))?;

    if existing.is_some() {
        return Ok(format!(
            "Plugin '{canonical_name}' is already associated with application '{app_name}' \
             in namespace '{ns}' (no-op)."
        ));
    }

    use sea_orm::ActiveValue::Set;

    let now_val = {
        use std::time::SystemTime;
        let d = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("system clock before UNIX epoch");
        sea_orm::entity::prelude::DateTimeUtc::from_timestamp(d.as_secs() as i64, d.subsec_nanos())
            .expect("timestamp out of range")
    };

    let model = application_plugins::ActiveModel {
        id: Set(uuid::Uuid::new_v4().to_string()),
        application_id: Set(app_id.clone()),
        plugin_name: Set(canonical_name.clone()),
        created_at: Set(now_val),
    };

    application_plugins::Entity::insert(model)
        .exec(&state.db)
        .await
        .map_err(|e| format!("database error: {e}"))?;

    Ok(format!(
        "Plugin '{canonical_name}' associated with application '{app_name}' in namespace '{ns}'. \
         The plugin reconciler will begin running it against all deployments within 30 seconds."
    ))
}

async fn tool_disassociate_plugin(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ns = args["namespace"].as_str().ok_or("missing namespace")?;
    let app_name = args["application_name"]
        .as_str()
        .ok_or("missing application_name")?;
    let plugin_name = args["plugin_name"].as_str().ok_or("missing plugin_name")?;

    let app_id = format!("{ns}/{app_name}");

    // Bug 2: use case-insensitive comparison so that "AWS" and "aws" match the
    // same stored row regardless of how the name was originally cased.

    let deleted = application_plugins::Entity::delete_many()
        .filter(application_plugins::Column::ApplicationId.eq(&app_id))
        .filter(
            Expr::expr(Func::lower(Expr::col(
                application_plugins::Column::PluginName,
            )))
            .eq(plugin_name.to_lowercase()),
        )
        .exec(&state.db)
        .await
        .map_err(|e| format!("database error: {e}"))?;

    if deleted.rows_affected == 0 {
        return Err(format!(
            "plugin '{plugin_name}' is not associated with application '{app_name}' in namespace '{ns}'"
        ));
    }

    Ok(format!(
        "Plugin '{plugin_name}' disassociated from application '{app_name}' in namespace '{ns}'."
    ))
}

// ---------------------------------------------------------------------------
// Agent Feedback tool implementation
// ---------------------------------------------------------------------------

async fn tool_submit_agent_feedback(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let category = args["category"].as_str().ok_or("category is required")?;
    let summary = args["summary"].as_str().ok_or("summary is required")?;
    let detail = args["detail"].as_str().ok_or("detail is required")?;

    let valid_categories = [
        "missing_tool",
        "mcp_tuning",
        "workflow",
        "documentation",
        "other",
    ];
    if !valid_categories.contains(&category) {
        return Err(format!(
            "invalid category '{}'; must be one of: {}",
            category,
            valid_categories.join(", ")
        ));
    }

    let suggested_tool_name = args["suggested_tool_name"].as_str().map(|s| s.to_string());
    let suggested_prompt = args["suggested_prompt"].as_str().map(|s| s.to_string());

    let now = {
        use std::time::SystemTime;
        let d = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("system clock before UNIX epoch");
        sea_orm::entity::prelude::DateTimeUtc::from_timestamp(d.as_secs() as i64, d.subsec_nanos())
            .expect("timestamp out of range")
    };

    use sea_orm::ActiveValue::Set;
    let model = agent_feedback::ActiveModel {
        id: Set(uuid::Uuid::new_v4().to_string()),
        created_at: Set(now),
        category: Set(category.to_string()),
        summary: Set(summary.to_string()),
        detail: Set(detail.to_string()),
        suggested_tool_name: Set(suggested_tool_name),
        suggested_prompt: Set(suggested_prompt),
        status: Set("pending".to_string()),
        reviewed_at: Set(None),
    };

    use sea_orm::EntityTrait as _;
    agent_feedback::Entity::insert(model)
        .exec(&state.db)
        .await
        .map_err(|e| format!("db error: {e}"))?;

    Ok(format!(
        "Feedback recorded (category: {category}): {summary}"
    ))
}

// ---------------------------------------------------------------------------
// prompts/list + prompts/get
// ---------------------------------------------------------------------------

pub(super) fn handle_prompts_list(request: &JsonRpcRequest) -> JsonRpcResponse {
    success_response(
        request,
        serde_json::json!({
            "prompts": [
                {
                    "name": "pre-deployment-check",
                    "description": "Review the current project directory to check if the application is ready to be onboarded to deckwatch",
                    "arguments": []
                },
                {
                    "name": "deployment-readiness-check",
                    "description": "Check if a deployed application on the cluster is healthy and properly configured in deckwatch",
                    "arguments": [
                        {"name": "namespace", "description": "Kubernetes namespace", "required": true},
                        {"name": "deployment_name", "description": "Deployment name", "required": true}
                    ]
                }
            ]
        }),
    )
}

pub(super) fn handle_prompts_get(request: &JsonRpcRequest) -> JsonRpcResponse {
    let params = &request.params;

    let name = match params["name"].as_str() {
        Some(n) => n,
        None => return error_response(request, -32602, "Missing 'name' parameter"),
    };

    match name {
        "pre-deployment-check" => {
            let prompt_text = r#"You are reviewing the current project directory to determine if this application is ready to be onboarded to deckwatch for Kubernetes deployment.

IMPORTANT CONTEXT: Deckwatch includes a built-in GitOps pipeline. When a git push is detected, deckwatch automatically builds a container image using Kaniko and deploys it — no external CI/CD system (GitHub Actions, Jenkins, GitLab CI, etc.) is required or expected. Do NOT recommend setting up a CI pipeline; deckwatch IS the pipeline.

Analyze the codebase and report a checklist with pass/fail for each item:

1. **Dockerfile exists**: Look for a Dockerfile (or Dockerfile.*) in the project root. Check that it builds a runnable container — verify it has a CMD or ENTRYPOINT. Deckwatch uses Kaniko to build this image on every git push.
2. **Git repository with remote**: Check if this is a git repo with a remote origin configured (`git remote -v`). Deckwatch polls this URL to detect new commits and trigger builds — this is the deployment trigger, replacing a traditional CI pipeline.
3. **Container port exposed**: Check the Dockerfile for an EXPOSE directive. Deckwatch needs to know which port the app listens on to configure the Service and readiness probe.
4. **Health endpoint**: Search the codebase for a health check endpoint (e.g. `/health`, `/healthz`, `/readyz`, `/ping`). Deckwatch configures Kubernetes readiness and liveness probes against these automatically.
5. **No secrets in code**: Scan for hardcoded passwords, API keys, tokens, or credentials in source code. These must be in Kubernetes Secrets or managed via deckwatch's plugin system — never baked into the image.
6. **Environment variables documented**: Look for `.env` files, environment variable references in code or config files. List which env vars the app needs — these will be configured on the deckwatch deployment, not in a CI system.
7. **Dependencies pinned**: Check if dependency versions are pinned (requirements.txt with ==, Cargo.lock, package-lock.json, go.sum). Unpinned dependencies cause non-reproducible Kaniko builds.
8. **Database not localhost**: Check for database connection strings. Flag if SQLite, localhost, or 127.0.0.1 is used — production workloads need an external database reachable from the cluster.
9. **Startup time**: Check for long startup sequences (migrations, cache warming). If present, a Kubernetes startup probe should be configured in addition to the readiness probe.
10. **.dockerignore exists**: Check for a .dockerignore file. Missing it causes Kaniko to send the full source tree as build context, significantly slowing builds. Flag any large directories (node_modules, .git, test fixtures) that should be excluded.

Format the output as a checklist with a checkmark or X for each item, with specific details on what needs to be fixed for any failing checks. End with a summary of whether the app is ready for deckwatch onboarding, and remind the user that no external CI pipeline is needed — deckwatch handles image builds automatically."#;

            success_response(
                request,
                serde_json::json!({
                    "description": "Review the current project directory to check if the application is ready to be onboarded to deckwatch",
                    "messages": [{
                        "role": "user",
                        "content": {
                            "type": "text",
                            "text": prompt_text
                        }
                    }]
                }),
            )
        }
        "deployment-readiness-check" => {
            let args = &params["arguments"];
            let ns = args["namespace"].as_str().unwrap_or("default");
            let dep = args["deployment_name"].as_str().unwrap_or("my-app");

            let prompt_text = format!(
                r#"You are evaluating whether the application "{dep}" in namespace "{ns}" is ready for production on deckwatch. Deckwatch builds and deploys images automatically via GitOps — no external CI/CD pipeline is required or expected. Run the following checks using the available MCP tools and report a checklist with pass/fail for each item:

1. **Deployment exists**: Call `get_deployment` for namespace "{ns}", name "{dep}"
2. **GitOps configured**: Call `get_gitops` — check repo_url, branch, and dockerfile_path are set. If not configured, this deployment is managed manually rather than via GitOps and won't receive automatic updates on git push.
3. **Last build status**: If GitOps is configured, check last_build_status — flag if "failed" or "building" is stuck
4. **Database**: Check DATABASE_URL env var — flag if pointing to localhost, sqlite, or 127.0.0.1
5. **Resource limits**: Check resource_limits and resource_requests are both set
6. **Readiness probe**: Check readiness_probe is configured — required for zero-downtime rollouts
7. **Ingress**: Call `list_ingresses` in namespace "{ns}" — check an ingress exists for this service
8. **Pod health**: Call `list_pods` in namespace "{ns}" — check all pods are Running/Ready with zero restarts
9. **Image pull errors**: Verify no ImagePullBackOff or ErrImagePull on any pod
10. **OOMKilled**: Check if any pod has been OOMKilled — indicates memory limits are too low

Format the output as a checklist with a checkmark or X for each item, with details on what needs to be fixed for failing checks."#,
            );

            success_response(
                request,
                serde_json::json!({
                    "description": "Check if an application is ready to be deployed and managed by deckwatch",
                    "messages": [{
                        "role": "user",
                        "content": {
                            "type": "text",
                            "text": prompt_text
                        }
                    }]
                }),
            )
        }
        _ => error_response(request, -32602, &format!("Unknown prompt: {name}")),
    }
}

// ── apply_manifest — YAML/JSON transparent wrapper ──────────────────────────

async fn tool_mcp_apply_manifest(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<String, String> {
    let manifest_str = args["manifest"].as_str().ok_or("manifest is required")?;

    // Parse as YAML (JSON is valid YAML, so this handles both).
    let parsed: serde_json::Value = serde_yaml::from_str(manifest_str)
        .map_err(|e| format!("Failed to parse manifest as YAML/JSON: {e}"))?;

    // Rebuild args with the manifest serialised as a JSON string so that the
    // upstream mcp-k8s handler receives what it actually expects.
    let mut new_args = args.clone();
    new_args["manifest"] = serde_json::Value::String(parsed.to_string());

    mcp_k8s_tool(state, "apply_manifest", &new_args).await
}

// ── exec_pod — non-interactive one-shot command execution ───────────────────

async fn tool_mcp_exec_pod(state: &AppState, args: &serde_json::Value) -> Result<String, String> {
    use kube::api::AttachParams;
    use tokio::io::AsyncReadExt;

    let ns = args["namespace"].as_str().ok_or("namespace required")?;
    let pod_name = args["pod_name"]
        .as_str()
        .or_else(|| args["name"].as_str())
        .ok_or("pod_name required")?;
    let command = args["command"].as_str().ok_or("command required")?;
    let container = args["container"].as_str().map(|s| s.to_string());

    let pods_api = state.pods_api(ns).map_err(|e| e.to_string())?;

    let mut params = AttachParams::default()
        .stdout(true)
        .stderr(true)
        .stdin(false);
    if let Some(c) = container.as_deref() {
        params = params.container(c);
    }

    // Split on whitespace so simple commands work without a shell wrapper.
    // Callers that need shell features should prefix with `sh -c`.
    let cmd_parts: Vec<&str> = command.split_whitespace().collect();

    let mut attached = pods_api
        .exec(pod_name, cmd_parts, &params)
        .await
        .map_err(|e| format!("exec failed: {e}"))?;

    let mut output = String::new();

    if let Some(mut stdout) = attached.stdout() {
        let mut buf = Vec::new();
        stdout.read_to_end(&mut buf).await.ok();
        output.push_str(&String::from_utf8_lossy(&buf));
    }

    if let Some(mut stderr) = attached.stderr() {
        let mut buf = Vec::new();
        stderr.read_to_end(&mut buf).await.ok();
        let stderr_text = String::from_utf8_lossy(&buf);
        if !stderr_text.is_empty() {
            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str("[stderr]\n");
            output.push_str(&stderr_text);
        }
    }

    let _ = attached.join().await;
    Ok(output)
}

#[cfg(test)]
#[path = "mcp_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "mcp_plugin_events_tests.rs"]
mod plugin_events_tests;

#[cfg(test)]
#[path = "mcp_tool_telemetry_tests.rs"]
mod tool_telemetry_tests;

#[cfg(test)]
#[path = "mcp_tool_audit_tests.rs"]
mod tool_audit_tests;

#[cfg(test)]
#[path = "mcp_validate_plugin_tests.rs"]
mod validate_plugin_tests;

#[cfg(test)]
#[path = "mcp_guardrail_tool_tests.rs"]
mod guardrail_tool_tests;

#[cfg(test)]
#[path = "mcp_deployment_plugins_tests.rs"]
mod deployment_plugins_tests;

#[cfg(test)]
#[path = "mcp_ingress_policy_tests.rs"]
mod ingress_policy_tests;
