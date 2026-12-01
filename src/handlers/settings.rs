use std::collections::BTreeMap;

use axum::extract::{Path, State};
use axum::Json;
use k8s_openapi::api::core::v1::ConfigMap;
use sea_orm::entity::prelude::*;
use sea_orm::ActiveValue::Set;
use serde::{Deserialize, Serialize};

use crate::entities::settings as settings_entity;
use crate::error::AppError;
use crate::handlers::mcp_guardrails::{GuardrailChange, McpGuardrails};
use crate::metrics::K8sTimer;
use crate::notifications::{NotificationClient, NotificationEvent};
use crate::outbound::{
    display_origin, Endpoint, EndpointBinding, EndpointId, EndpointPolicy, EndpointSettings,
};
use crate::state::AppState;
use crate::telemetry::endpoints::{ObservabilitySettings, Plan, Signal, SignalStatus};

const SETTINGS_KEY: &str = "settings";
const DB_SETTINGS_KEY: &str = "main";

/// Display name used for the auto-populated deckwatch registry entry. Kept
/// as a const so the frontend can special-case it (badge as "local", hide
/// the edit button in the settings screen).
pub const DECKWATCH_REGISTRY_NAME: &str = "Deckwatch Registry (local)";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeckwatchSettings {
    #[serde(default)]
    pub allowed_namespaces: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_resource_limits: Option<ResourceDefaults>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_storage_class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notifications: Option<NotificationSettings>,
    /// Managed list of Git repositories that operators can pick from in the
    /// GitOps dialog. A "Custom" option on the frontend still allows free-form
    /// URLs for one-off use.
    #[serde(default)]
    pub git_repositories: Vec<GitRepository>,
    /// Managed list of OCI registries. Replaces the ECR-only assumption in
    /// the legacy GitOps annotations -- anything OCI-compliant works.
    ///
    /// When the embedded registry is enabled, a "Deckwatch Registry (local)"
    /// entry is injected into the returned list on every GET; it is filtered
    /// out on PUT so it doesn't get persisted (the deployment env var is the
    /// source of truth).
    #[serde(default)]
    pub oci_registries: Vec<OciRegistry>,
    /// Shared Kubernetes Secret references holding a `token` key. Multiple
    /// deployments can reference the same entry so operators do not re-type
    /// the secret name per deployment.
    #[serde(default)]
    pub git_token_secrets: Vec<GitTokenSecret>,
    /// The trace viewer: where deckwatch queries traces and links to them.
    /// Optional so a settings ConfigMap that predates this field still
    /// deserializes; a missing block means "tracing not configured" and the
    /// tracing handler returns `unavailable_reason`. A PUT that omits it
    /// keeps the stored value (the Settings page doesn't edit it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracing: Option<TracingSettings>,
    /// Where deckwatch sends its own traces, log lines and metrics over
    /// OTLP/HTTP, and the Grafana the MCP activity page links to (Settings →
    /// Observability). The endpoints are read at startup, so a change
    /// applies at the next restart, and an `OTEL_EXPORTER_OTLP_*ENDPOINT`
    /// variable wins, per signal (`crate::telemetry::endpoints`). GET always
    /// returns the object; a PUT that omits it keeps the stored value.
    /// Validated on PUT, and every change is audit-logged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observability: Option<ObservabilitySettings>,
    /// Runtime toggle for Prometheus monitoring features (PodMonitor CRD
    /// management, per-deployment scrape configuration). When false, the
    /// monitoring endpoints return 404 and the frontend hides the section.
    /// Defaults to true so clusters with prometheus-operator get it
    /// automatically; operators on clusters without the CRDs toggle it off
    /// in the settings pane.
    #[serde(default = "default_true")]
    pub prometheus_enabled: bool,
    /// Runtime toggle for the Claude AI diagnostic provider. When false,
    /// the "Diagnose with AI" / "Fix with AI" buttons hide Claude as an
    /// option across all users. Defaults to true (the shipping provider).
    #[serde(default = "default_true")]
    pub ai_claude_enabled: bool,
    /// Runtime toggle for the Codex AI diagnostic provider. When false,
    /// Codex is hidden as an option. Defaults to true so it's available
    /// once the backend wiring ships.
    #[serde(default = "default_true")]
    pub ai_codex_enabled: bool,
    /// Runtime toggle for the Agent Feedback feature. When true, an MCP
    /// tool (`submit_agent_feedback`) is exposed so agents can record
    /// observations about missing tooling or suboptimal workflows.
    /// Defaults to false so the feature is opt-in.
    #[serde(default)]
    pub agent_feedback_enabled: bool,
    /// Selects which AI backend provider to use for Claude API calls.
    /// Supports native Anthropic API, Google Vertex AI, and AWS Bedrock.
    /// Defaults to `native` with the standard API key secret.
    #[serde(default)]
    pub ai_provider: AiProviderConfig,
    /// Encrypted API credentials stored in the database. Values are
    /// AES-256-GCM encrypted with the `DECKWATCH_ENCRYPTION_KEY`. On GET,
    /// non-null entries are masked as `"configured"` -- the actual key is
    /// never returned to the frontend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credentials: Option<EncryptedCredentials>,
    /// Named annotation presets for ingress creation. Admins define templates
    /// once (e.g. ALB annotations for EKS) and users pick one in the dialog.
    #[serde(default)]
    pub ingress_templates: Vec<IngressTemplate>,
    #[serde(default = "default_build_architectures")]
    pub build_architectures: Vec<BuildArchitecture>,
    #[serde(default = "default_build_settings")]
    pub build_settings: BuildSettings,
    /// External plugins to load at startup and on settings update. Each
    /// plugin is a compiled WASM binary fetched from a Git repository.
    #[serde(default)]
    pub plugins: Vec<PluginConfig>,
    /// URL of the plugin marketplace catalog JSON.
    /// Fetched client-side by the Marketplace page to browse and install plugins.
    /// Set to "" to disable the marketplace. Defaults to the official catalog.
    #[serde(default = "default_marketplace_url")]
    pub marketplace_url: String,
    /// Resource-scoped hints injected into MCP tool descriptions at `tools/list`
    /// time. Each hint is appended to the description of every tool in that
    /// resource group so the AI only sees it when the relevant tools are in scope.
    #[serde(default)]
    pub mcp_tuning: McpTuning,
    /// Overrides for upstream endpoints (Anthropic API, Vertex AI, Bedrock,
    /// GitHub). Empty fields use the defaults. GET always returns the
    /// object; a PUT that omits it keeps the stored value (older clients
    /// build their payload field by field). Validated on PUT, see
    /// `crate::outbound::endpoints`; stored credentials stay bound to the
    /// hosts they were saved for (`crate::outbound::binding`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoints: Option<EndpointSettings>,
}

/// Endpoints an Anthropic API key may be sent to.
pub const ANTHROPIC_KEY_ENDPOINTS: &[EndpointId] = &[EndpointId::AnthropicApi];
/// Endpoints a GCP service account key (or the token minted from it) may be
/// sent to.
pub const GCP_KEY_ENDPOINTS: &[EndpointId] = &[EndpointId::VertexToken, EndpointId::VertexApi];
/// GitHub endpoints a git token may be sent to (REST API, release and raw
/// plugin downloads). Tokens also go to the repository hosts named in GitOps
/// configs, which this binding does not cover.
pub const GIT_TOKEN_ENDPOINTS: &[EndpointId] = &[
    EndpointId::GithubApi,
    EndpointId::GithubWeb,
    EndpointId::GithubRaw,
];

fn default_marketplace_url() -> String {
    "https://market.deckwatch.io/catalog.json".to_string()
}

/// Per-resource-group instruction hints for MCP tools.
///
/// Each field is injected into the `description` of tools in that group at
/// `tools/list` time. `global` is additionally included in the server
/// instructions, the `instructions` of the `initialize` and `server/discover`
/// results (applies to all tool interactions).
///
/// Groups map to tools by name pattern:
/// - `namespaces`  → tools containing "namespace"
/// - `deployments` → tools containing "deployment" + scale/restart/rollback
/// - `applications`→ create_application, list_templates
/// - `gitops`      → tools containing "gitops" or "build"
/// - `ingresses`   → tools containing "ingress"
/// - `pods`        → tools containing "pod"
/// - `secrets`     → tools containing "secret"
/// - `nodes`       → tools containing "node"
/// - `storage`     → tools containing "pvc", "pv", or "storageclass"
/// - `plugins`     → tools containing "plugin"
///
/// `guardrails` is different: the switches of the embedded mcp-k8s tools
/// (workload policy, `apply_manifest`, Secret values, ...).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpTuning {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespaces: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployments: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applications: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gitops: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingresses: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pods: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nodes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugins: Option<String>,
    /// The guardrails of the embedded mcp-k8s tools
    /// (`crate::handlers::mcp_guardrails`); `None` means the defaults. GET
    /// always returns the object; a PUT that omits it keeps the stored
    /// value. Validated on PUT, and every change is audit-logged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guardrails: Option<McpGuardrails>,
}

impl McpTuning {
    /// The guardrail settings in effect: the stored ones, or the defaults.
    pub fn effective_guardrails(&self) -> McpGuardrails {
        self.guardrails.clone().unwrap_or_default()
    }
}

/// Encrypted credential storage. Each field holds an AES-256-GCM ciphertext
/// (base64 encoded) produced by [`crate::crypto::encrypt`]. Stored as-is in
/// the settings JSON blob in the database.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EncryptedCredentials {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gcp_sa_key: Option<String>,
    /// Endpoint origins recorded when the Anthropic API key was saved; the
    /// key is never sent anywhere else. Not secret, returned in clear.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_api_key_binding: Option<EndpointBinding>,
    /// Endpoint origins recorded when the GCP service account key was saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gcp_sa_key_binding: Option<EndpointBinding>,
}

/// Configuration for the AI provider backend. Tagged enum so the JSON
/// representation includes a `"type"` discriminator and only the fields
/// relevant to the chosen provider are present.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AiProviderConfig {
    Native {
        #[serde(default = "default_native_secret")]
        api_key_secret: String,
    },
    VertexAi {
        project_id: String,
        region: String,
        #[serde(default = "default_vertex_secret")]
        sa_key_secret: String,
    },
    Bedrock {
        region: String,
        #[serde(default)]
        model_id: String,
    },
}

impl Default for AiProviderConfig {
    fn default() -> Self {
        Self::Native {
            api_key_secret: default_native_secret(),
        }
    }
}

fn default_native_secret() -> String {
    "deckwatch-anthropic-api-key".to_string()
}

fn default_vertex_secret() -> String {
    "deckwatch-gcp-sa-key".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResourceDefaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_request: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_request: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_limit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_limit: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuthSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub tenant_id: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NotificationSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub webhook_url: String,
    #[serde(default)]
    pub event_types: Vec<String>,
    #[serde(default)]
    pub namespaces: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GitRepository {
    /// Display name shown in the dropdown. Must be unique within the list;
    /// the frontend uses it as a v-select item key.
    pub name: String,
    /// Clone URL (HTTPS). The GitOps poller talks to this via
    /// `/info/refs?service=git-upload-pack` using the associated token.
    pub url: String,
    /// Branch pre-selected when this repo is picked. The branch dropdown
    /// still populates from the live `/api/git/branches` query.
    #[serde(default)]
    pub default_branch: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OciRegistry {
    /// Display name shown in the dropdown.
    pub name: String,
    /// Registry hostname or full repository prefix. Kaniko's `--destination`
    /// uses `{url}:{tag}` verbatim, so include the repo path
    /// (e.g. `docker.io/myorg/api`) when the registry demands it.
    pub url: String,
    /// One of: `ecr`, `dockerhub`, `ghcr`, `gar`, `harbor`, `deckwatch`, `generic`.
    /// Descriptive today (used for the UI icon and future auth-mode hints) --
    /// the build path itself is OCI-generic.
    #[serde(default = "default_registry_type")]
    pub registry_type: String,
    /// True when this entry was injected by the server (the embedded
    /// deckwatch registry). The frontend uses this flag to hide edit +
    /// delete controls.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub builtin: bool,
}

fn default_registry_type() -> String {
    "generic".to_string()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GitTokenSecret {
    pub name: String,
    #[serde(default)]
    pub secret_name: String,
    #[serde(default)]
    pub namespace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted_token: Option<String>,
    /// GitHub endpoint origins recorded when `encrypted_token` was saved.
    /// Server-managed like the token itself: a PUT cannot change it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<EndpointBinding>,
}

/// The trace viewer's settings: where the tracing handler queries trace
/// summaries (`query_url`) and where the UI links to a trace (`ui_url`,
/// `backend_kind`). Written by the operator, through Helm
/// (`settings.defaults.tracing`, see `docs/TRACING.md` sec 6.3) or the
/// settings API.
///
/// `otlp_endpoint` and `otlp_insecure` are retired: they described a gRPC
/// write path for the OpenTelemetry Collector plugin, which is gone, and
/// nothing exports to them. deckwatch's own export uses
/// [`ObservabilitySettings`] (OTLP/HTTP). They stay so stored documents keep
/// their values, and while `otlp_endpoint` is set and
/// `observability.otlp_endpoint` isn't, deckwatch asks for the OTLP/HTTP
/// endpoint ([`retired_otlp_endpoint`]). The old value is not converted.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TracingSettings {
    /// `tempo` | `jaeger`. Controls the trace-URL template used by the
    /// frontend "Open in UI" deep-link. Blank/unknown defaults to `tempo`.
    #[serde(default)]
    pub backend_kind: String,
    /// Retired: was an OTLP/gRPC endpoint (`host:port`) for the OpenTelemetry
    /// Collector plugin. Not used; see [`TracingSettings`].
    #[serde(default)]
    pub otlp_endpoint: String,
    /// Retired with `otlp_endpoint`: whether that endpoint was plaintext.
    /// Not used.
    #[serde(default)]
    pub otlp_insecure: bool,
    /// HTTP URL the tracing handler proxies through to fetch trace summaries.
    /// Tempo: `http://<release>-tempo:3200`. Jaeger: `http://<release>-jaeger:16686`.
    /// Empty disables the tracing handler (returns `unavailable_reason`).
    #[serde(default)]
    pub query_url: String,
    /// Public deep-link base URL for the backend UI. Frontend opens
    /// `{ui_url}/trace/{trace_id}` (Jaeger) or a Grafana Explore URL with the
    /// datasource query pre-filled (Tempo). Empty hides the "Open in UI" link.
    #[serde(default)]
    pub ui_url: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IngressTemplate {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingress_class: Option<String>,
    #[serde(default)]
    pub annotations: BTreeMap<String, String>,
    #[serde(default)]
    pub is_default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildArchitecture {
    pub platform: String,
    pub arch: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BuildSettings {
    #[serde(default = "default_kaniko_image")]
    pub kaniko_image: String,
    #[serde(default = "default_crane_image")]
    pub crane_image: String,
    #[serde(default = "default_platform_flag")]
    pub platform_flag: String,
    #[serde(default)]
    pub extra_kaniko_args: Vec<String>,
    #[serde(default = "default_true")]
    pub cache_enabled: bool,
    #[serde(default = "default_snapshot_mode")]
    pub snapshot_mode: String,
    #[serde(default)]
    pub docker_media_types: bool,
    #[serde(default = "default_job_ttl")]
    pub job_ttl_seconds: i32,
    #[serde(default)]
    pub kaniko_backoff_limit: i32,
    #[serde(default = "default_crane_backoff")]
    pub crane_backoff_limit: i32,
}

fn default_kaniko_image() -> String {
    "gcr.io/kaniko-project/executor:v1.24.0".to_string()
}

fn default_crane_image() -> String {
    "gcr.io/go-containerregistry/crane:latest".to_string()
}

fn default_platform_flag() -> String {
    "--custom-platform".to_string()
}

fn default_snapshot_mode() -> String {
    "redo".to_string()
}

fn default_job_ttl() -> i32 {
    3600
}

fn default_crane_backoff() -> i32 {
    1
}

pub fn default_build_settings() -> BuildSettings {
    BuildSettings {
        kaniko_image: default_kaniko_image(),
        crane_image: default_crane_image(),
        platform_flag: default_platform_flag(),
        extra_kaniko_args: Vec::new(),
        cache_enabled: true,
        snapshot_mode: default_snapshot_mode(),
        docker_media_types: false,
        job_ttl_seconds: default_job_ttl(),
        kaniko_backoff_limit: 0,
        crane_backoff_limit: default_crane_backoff(),
    }
}

pub fn default_build_architectures() -> Vec<BuildArchitecture> {
    vec![
        BuildArchitecture {
            platform: "linux/amd64".into(),
            arch: "amd64".into(),
            enabled: true,
        },
        BuildArchitecture {
            platform: "linux/arm64".into(),
            arch: "arm64".into(),
            enabled: true,
        },
    ]
}

/// Where deckwatch fetches the compiled WASM binary for a plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PluginSource {
    /// Fetch a file from a GitHub repository via raw.githubusercontent.com
    /// (when `use_release` is false) or from a GitHub Release asset
    /// (when `use_release` is true).
    Github {
        /// `"owner/repo"` — e.g. `"alexconrey/deckwatch-plugin-example"`.
        repo: String,
        /// Git ref: tag, branch, or full SHA.
        #[serde(rename = "ref")]
        git_ref: String,
        /// Path to the `.wasm` file within the repo or release assets.
        path: String,
        /// When true, download from GitHub Releases instead of raw file.
        #[serde(default)]
        use_release: bool,
    },
    /// Arbitrary HTTPS URL — for self-hosted Gitea, Forgejo, S3, etc.
    Url { url: String },
    /// Locally uploaded WASM binary stored on the deckwatch server.
    /// Set automatically by `POST /api/plugins/{name}/upload`. Intended for
    /// local development — upload a locally-built WASM without pushing to GitHub.
    Upload {
        /// Filename under the uploads directory (e.g. `"aws.wasm"`).
        filename: String,
    },
}

/// Configuration for a single external plugin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginConfig {
    /// Unique name used in annotation keys (e.g. `deckwatch.plugin-env/<name>`).
    /// Must be a valid Kubernetes annotation suffix: lowercase alphanumeric + `-`.
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub source: PluginSource,
    /// Name of a `git_token_secrets` entry to use for authenticated fetches
    /// (private repos). Leave unset for public repos.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_secret: Option<String>,
    /// Hosts the plugin is permitted to reach via extism's HTTP host function.
    /// Supports glob patterns, e.g. `"*.amazonaws.com"`, `"vault.corp.internal"`.
    /// An empty list denies all outbound HTTP from the plugin.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    /// Arbitrary key-value pairs injected into the plugin's extism config
    /// namespace. The plugin reads these via `extism_pdk::config::get("KEY")`.
    ///
    /// Use this to pass credentials, endpoints, or any cloud-specific config
    /// without deckwatch needing to know about the underlying cloud provider.
    /// For example an AWS plugin operator would set `AWS_ACCESS_KEY_ID`,
    /// `AWS_SECRET_ACCESS_KEY`, and `AWS_REGION` here; a GCP plugin operator
    /// would set `GCP_SERVICE_ACCOUNT_JSON`; and so on.
    ///
    /// Values are stored in the settings blob — use `git_token_secrets` for
    /// values that need rotation, or store long-lived credentials in a
    /// Kubernetes Secret and reference it from your plugin's logic.
    #[serde(default)]
    pub config: std::collections::BTreeMap<String, String>,
    /// Environment variable names to read from the deckwatch process environment
    /// and inject into the plugin's extism config at invocation time. Injected
    /// values overwrite any same-named key in `config`, so live credentials
    /// (e.g. rotated by a Kubernetes secret or IRSA) always win over static
    /// config entries.
    ///
    /// Use this for values already present as pod environment variables,
    /// for example `inherit_env_keys: ["AWS_REGION", "AWS_ROLE_ARN"]`.
    ///
    /// deckwatch's own secrets are never passed: `DECKWATCH_ENCRYPTION_KEY`,
    /// `DECKWATCH_DATABASE_URL`, static AWS credentials (`AWS_ACCESS_KEY_ID`,
    /// `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`) and the OTLP exporter's
    /// `OTEL_EXPORTER_OTLP_*HEADERS`. The call reports a `plugin.policy_rejected`
    /// warning instead.
    #[serde(default)]
    pub inherit_env_keys: Vec<String>,
    /// Reads the contents of files whose paths are stored in environment variables,
    /// injecting the file content into the plugin's extism config.
    ///
    /// Keys are the config key to inject; values are the env var whose value is
    /// the file path. For example, to pass a workload identity token to a plugin:
    /// `{ "AWS_IDENTITY_TOKEN": "AWS_WEB_IDENTITY_TOKEN_FILE" }`
    ///
    /// Deckwatch reads `$AWS_WEB_IDENTITY_TOKEN_FILE` from its filesystem and
    /// injects the file content as `AWS_IDENTITY_TOKEN` into the plugin config.
    /// This is cloud-agnostic — deckwatch has no knowledge of what the file
    /// contains. The plugin is responsible for using it (e.g. STS exchange).
    ///
    /// Injected after `inherit_env_keys` so file contents override env vars
    /// of the same name.
    #[serde(default)]
    pub inherit_env_file_keys: std::collections::BTreeMap<String, String>,
    /// Expected SHA-256 hex digest of the fetched WASM binary. When set,
    /// deckwatch verifies the digest after download and rejects the binary if
    /// it doesn't match. When absent, a warning is logged and the binary is
    /// loaded anyway (useful for development; production deployments should
    /// always pin a checksum).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Admin-set MCP tuning values for this plugin.
    /// Keys match McpTuningField.key values declared in the plugin's metadata.
    /// Values are added to the MCP server instructions (`initialize` and
    /// `server/discover`) as a [Plugin: name] block so the AI sees current
    /// naming conventions.
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub mcp_tuning: std::collections::HashMap<String, String>,
}

pub async fn get_settings(
    State(state): State<AppState>,
) -> Result<Json<DeckwatchSettings>, AppError> {
    let mut settings = load_settings_from_db(&state).await;
    inject_builtin_registry(&state, &mut settings);
    settings
        .endpoints
        .get_or_insert_with(EndpointSettings::default);
    settings
        .observability
        .get_or_insert_with(ObservabilitySettings::default);
    settings
        .mcp_tuning
        .guardrails
        .get_or_insert_with(McpGuardrails::default);
    // This route is public (the SPA reads `auth` from it before login), so
    // it must never return secrets: replace them with MASKED_VALUE.
    mask_secrets(&mut settings, &public_plugin_config_keys(&state).await);
    Ok(Json(settings))
}

/// Placeholder returned in place of secret values. The frontend already keys
/// off this exact string (credential badges, PluginSettingsPage secret
/// inputs). `put_settings` swaps it back for the stored value.
pub const MASKED_VALUE: &str = "configured";

/// Plugin config keys that loaded plugins declare as non-secret in their
/// `config_schema`, keyed by plugin name. These are the only plugin config
/// values returned in clear.
pub async fn public_plugin_config_keys(
    state: &AppState,
) -> std::collections::HashMap<String, std::collections::HashSet<String>> {
    state
        .plugins
        .read()
        .await
        .iter()
        .map(|p| {
            let keys = p
                .metadata
                .config_schema
                .iter()
                .filter(|f| f.field_type != crate::plugins::ConfigFieldType::Secret)
                .map(|f| f.key.clone())
                .collect();
            (p.name.clone(), keys)
        })
        .collect()
}

/// Replace every secret in `settings` with [`MASKED_VALUE`] before it leaves
/// the server. Empty values stay empty so the UI can still tell "unset" from
/// "set".
///
/// `plugins[].config` is documented as the place for cloud credentials
/// (`AWS_SECRET_ACCESS_KEY`, service-account JSON, ...), so it fails closed:
/// a value is only shown when the plugin's schema declares that key
/// non-secret.
fn mask_secrets(
    settings: &mut DeckwatchSettings,
    public_plugin_keys: &std::collections::HashMap<String, std::collections::HashSet<String>>,
) {
    let mask = |v: &mut String| {
        if !v.is_empty() {
            *v = MASKED_VALUE.to_string();
        }
    };
    if let Some(creds) = &mut settings.credentials {
        for v in [&mut creds.anthropic_api_key, &mut creds.gcp_sa_key]
            .into_iter()
            .flatten()
        {
            mask(v);
        }
    }
    for t in &mut settings.git_token_secrets {
        if let Some(v) = &mut t.encrypted_token {
            mask(v);
        }
    }
    if let Some(n) = &mut settings.notifications {
        // Slack/Teams/Discord incoming-webhook URLs are bearer credentials.
        mask(&mut n.webhook_url);
    }
    for p in &mut settings.plugins {
        let public = public_plugin_keys.get(&p.name);
        for (key, value) in p.config.iter_mut() {
            if plugin_value_is_masked(public, key) {
                mask(value);
            }
        }
    }
}

/// Whether [`mask_secrets`] masks plugin config `key`: every key except the
/// ones the loaded plugin declares non-secret (`public`).
fn plugin_value_is_masked(public: Option<&std::collections::HashSet<String>>, key: &str) -> bool {
    !public.is_some_and(|keys| keys.contains(key))
}

/// Drop the stored config values of `plugin` that [`mask_secrets`] masks,
/// for a plugin about to run a binary they weren't entered for. Empty values
/// stay. Returns the keys dropped.
pub fn drop_masked_config(
    plugin: &mut PluginConfig,
    public: Option<&std::collections::HashSet<String>>,
) -> Vec<String> {
    let dropped: Vec<String> = plugin
        .config
        .iter()
        .filter(|(key, value)| !value.is_empty() && plugin_value_is_masked(public, key))
        .map(|(key, _)| key.clone())
        .collect();
    for key in &dropped {
        plugin.config.remove(key);
    }
    dropped
}

/// What changed about the code a plugin runs, if anything. Its stored
/// secrets are bound to that code: masked config values are restored only
/// into the plugin they were entered for, so whoever can edit settings can't
/// hand them to other code (#207's write-only guarantee, as #253 binds
/// credentials to their endpoint).
///
/// - `source`: any change, since it's other code;
/// - `sha256`: a changed or removed pin (adding one only narrows what runs).
pub fn secret_binding_change(
    stored: &PluginConfig,
    incoming: &PluginConfig,
) -> Option<&'static str> {
    if stored.source != incoming.source {
        return Some("source");
    }
    if stored.sha256.is_some() && stored.sha256 != incoming.sha256 {
        return Some("sha256 pin");
    }
    None
}

/// Reverse [`mask_secrets`] on a settings document submitted by a client,
/// using the stored copy.
///
/// * `credentials` (including their endpoint bindings) and
///   `git_token_secrets[].encrypted_token` / `.binding` are server-managed
///   (only `POST /api/settings/credentials` and the git-token routes change
///   them), so they always come from `stored`. The frontend
///   omits `credentials` from its payload and some pages PUT the masked GET
///   response back verbatim, so taking them from the request used to wipe or
///   corrupt the stored ciphertext.
/// * `notifications.webhook_url` and `plugins[].config` values still equal
///   to [`MASKED_VALUE`] are replaced by the stored value. A masked plugin
///   value with nothing stored under that key (e.g. the key was renamed in
///   the UI) is rejected rather than persisting the placeholder, and so is
///   every masked value of a plugin whose source or pin changed
///   ([`secret_binding_change`]): those must be entered again.
fn restore_secrets(
    incoming: &mut DeckwatchSettings,
    stored: &DeckwatchSettings,
) -> Result<(), String> {
    incoming.credentials.clone_from(&stored.credentials);

    for t in &mut incoming.git_token_secrets {
        let stored_entry = stored.git_token_secrets.iter().find(|s| s.name == t.name);
        t.encrypted_token = stored_entry.and_then(|s| s.encrypted_token.clone());
        // The binding says where the token may be sent; only the server
        // records it, when the token is saved.
        t.binding = stored_entry.and_then(|s| s.binding.clone());
    }

    if let Some(n) = &mut incoming.notifications {
        if n.webhook_url == MASKED_VALUE {
            n.webhook_url = stored
                .notifications
                .as_ref()
                .map(|s| s.webhook_url.clone())
                .unwrap_or_default();
        }
    }

    for p in &mut incoming.plugins {
        let stored_plugin = stored.plugins.iter().find(|s| s.name == p.name);
        let change = stored_plugin.and_then(|s| secret_binding_change(s, p));
        if let Some(change) = change {
            let masked: Vec<&str> = p
                .config
                .iter()
                .filter(|(_, v)| *v == MASKED_VALUE)
                .map(|(k, _)| k.as_str())
                .collect();
            if !masked.is_empty() {
                return Err(format!(
                    "plugin '{}' has a new {change}, so the values stored for it aren't passed \
                     on; re-enter {} (still the masked placeholder \"{MASKED_VALUE}\")",
                    p.name,
                    masked.join(", ")
                ));
            }
        }
        let stored_config = stored_plugin.map(|s| &s.config);
        for (key, value) in p.config.iter_mut() {
            if value != MASKED_VALUE {
                continue;
            }
            match stored_config.and_then(|c| c.get(key)) {
                Some(original) => value.clone_from(original),
                None => {
                    return Err(format!(
                        "plugin '{}' config key '{key}' still holds the masked placeholder \
                         \"{MASKED_VALUE}\" and has no stored value; re-enter the value",
                        p.name
                    ))
                }
            }
        }
    }
    Ok(())
}

/// Load settings from the database. If the DB row doesn't exist yet, attempt
/// a one-time migration from the legacy ConfigMap. If neither source has data,
/// return compiled-in defaults.
pub async fn load_settings_from_db(state: &AppState) -> DeckwatchSettings {
    // Try database first.
    match settings_entity::Entity::find_by_id(DB_SETTINGS_KEY)
        .one(&state.db)
        .await
    {
        Ok(Some(row)) => {
            if let Ok(s) = serde_json::from_str::<DeckwatchSettings>(&row.value) {
                return s;
            }
            tracing::warn!("settings row in DB has invalid JSON; falling back to defaults");
        }
        Ok(None) => {
            // DB is empty -- try to seed from the legacy ConfigMap so existing
            // deployments don't lose their settings on upgrade.
            if let Some(s) = migrate_settings_from_configmap(state).await {
                return s;
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "failed to query settings from DB");
        }
    }
    default_settings(state)
}

/// The `observability` block (the OTLP endpoints in Settings →
/// Observability) for OpenTelemetry injection into application workloads
/// (`crate::otel_inject`). Unlike [`load_settings_from_db`], a database error
/// or a settings row that doesn't parse is an error rather than the
/// defaults: with the defaults, injection would see no endpoints and remove
/// its variables from every workload.
pub async fn load_observability_strict(state: &AppState) -> Result<ObservabilitySettings, String> {
    match settings_entity::Entity::find_by_id(DB_SETTINGS_KEY)
        .one(&state.db)
        .await
    {
        Ok(Some(row)) => serde_json::from_str::<DeckwatchSettings>(&row.value)
            .map(|s| s.observability.unwrap_or_default())
            .map_err(|e| format!("the settings row is not valid JSON: {e}")),
        Ok(None) => Ok(load_settings_from_db(state)
            .await
            .observability
            .unwrap_or_default()),
        Err(e) => Err(format!("failed to read the settings: {e}")),
    }
}

/// The settings row from the database alone: `Ok(None)` when none has been
/// saved. Unlike [`load_settings_from_db`] it never falls back to the legacy
/// ConfigMap, so it never calls the Kubernetes API, and a row that can't be
/// read or parsed is an error rather than the defaults. For settings that
/// postdate that migration and are read on hot paths, such as the MCP
/// guardrails on every tool call.
pub async fn load_stored_settings(
    db: &sea_orm::DatabaseConnection,
) -> Result<Option<DeckwatchSettings>, String> {
    let row = settings_entity::Entity::find_by_id(DB_SETTINGS_KEY)
        .one(db)
        .await
        .map_err(|e| e.to_string())?;
    row.map(|row| serde_json::from_str(&row.value).map_err(|e| e.to_string()))
        .transpose()
}

/// One-time migration: read the settings ConfigMap and persist it into the
/// database so subsequent reads go straight to the DB. Returns the migrated
/// settings on success, or `None` if no ConfigMap exists.
async fn migrate_settings_from_configmap(state: &AppState) -> Option<DeckwatchSettings> {
    let api = match state.configmaps_api(&state.settings_namespace) {
        Ok(a) => a,
        Err(_) => return None,
    };
    let t = K8sTimer::new("configmaps", "get");
    let cm = match api.get(&state.settings_configmap_name).await {
        Ok(cm) => {
            t.finish(true);
            cm
        }
        Err(_) => {
            t.finish(false);
            return None;
        }
    };
    let settings = parse_settings(&cm);
    // Persist to DB so we never read the ConfigMap again.
    if let Err(e) = upsert_settings_to_db(&state.db, &settings).await {
        tracing::warn!(error = %e, "failed to seed DB from ConfigMap; will retry next read");
    } else {
        tracing::info!("migrated settings from ConfigMap to database");
    }
    Some(settings)
}

pub async fn put_settings(
    State(state): State<AppState>,
    Json(mut settings): Json<DeckwatchSettings>,
) -> Result<Json<DeckwatchSettings>, AppError> {
    // Strip the injected builtin entry before persisting -- it's derived
    // from the deployment env var, not user data.
    settings.oci_registries.retain(|r| !r.builtin);

    // Clients only ever see masked secrets; put the real values back (and
    // keep server-managed credentials) before persisting.
    let stored = load_settings_from_db(&state).await;
    restore_secrets(&mut settings, &stored).map_err(AppError::BadRequest)?;

    let policy = crate::outbound::global().policy();
    let endpoint_changes = apply_endpoint_update(&mut settings, &stored, &policy)?;
    let observability_changes = apply_observability_update(&mut settings, &stored)?;
    let guardrail_changes = apply_guardrail_update(&mut settings, &stored)?;
    // The Settings page doesn't edit (or send) the trace viewer's settings.
    if settings.tracing.is_none() {
        settings.tracing.clone_from(&stored.tracing);
    }
    validate_ai_provider_region(&settings.ai_provider)?;
    // Plugins that now run other code.
    let plugin_changes: Vec<(String, &str)> = settings
        .plugins
        .iter()
        .filter_map(|p| {
            let before = stored.plugins.iter().find(|s| s.name == p.name)?;
            Some((p.name.clone(), secret_binding_change(before, p)?))
        })
        .collect();

    for t in &mut settings.git_token_secrets {
        if t.namespace.is_empty() {
            t.namespace.clone_from(&state.settings_namespace);
        }
    }

    upsert_settings_to_db(&state.db, &settings)
        .await
        .map_err(|e| AppError::BadRequest(format!("failed to save settings: {e}")))?;
    // Disabled and removed plugins no longer have a status.
    state
        .plugin_telemetry
        .keep_plugins(crate::plugins::enabled_plugin_names(&settings));

    for (name, change) in &plugin_changes {
        if let Err(e) = crate::audit::log_action(
            &state.db,
            "update",
            "plugin",
            name,
            "",
            &format!("changed the {change} of plugin '{name}'"),
            "",
        )
        .await
        {
            tracing::warn!(error = %e, "failed to write audit log for plugin change");
        }
    }

    for change in &endpoint_changes {
        if let Err(e) = crate::audit::log_action(
            &state.db,
            "update",
            "settings",
            &format!("endpoints.{}", change.id.setting_name()),
            "",
            &change.describe(),
            "",
        )
        .await
        {
            tracing::warn!(error = %e, "failed to write audit log for endpoint change");
        }
    }

    for change in &observability_changes {
        if let Err(e) = crate::audit::log_action(
            &state.db,
            "update",
            "settings",
            change.setting,
            "",
            &change.describe(),
            "",
        )
        .await
        {
            tracing::warn!(error = %e, "failed to write audit log for observability setting change");
        }
    }

    for change in &guardrail_changes {
        if let Err(e) = crate::audit::log_action(
            &state.db,
            "update",
            "settings",
            &change.setting(),
            "",
            &change.describe(),
            "",
        )
        .await
        {
            tracing::warn!(error = %e, "failed to write audit log for MCP guardrail change");
        }
    }

    // A removed or disabled plugin stops running now, even the last one.
    crate::plugins::unload_disabled(&state, &settings).await;

    // Re-fetch plugins in the background so the response isn't delayed by
    // network I/O. The new plugin set is live for subsequent deploys, unless
    // the plugin settings changed again meanwhile.
    if !settings.plugins.is_empty() {
        let state_clone = state.clone();
        let plugins_snapshot = settings.plugins.clone();
        tokio::spawn(async move {
            let s = plugin_fetch_settings(&state_clone, plugins_snapshot.clone()).await;
            let loaded = crate::plugins::fetch_plugins(&s, &state_clone).await;
            tracing::info!(count = loaded.len(), "plugin refresh complete");
            crate::plugins::install_reload(
                &state_clone,
                crate::plugins::ReloadedFrom::All(&plugins_snapshot),
                loaded,
            )
            .await;
        });
    }

    if let Err(e) = crate::audit::log_action(
        &state.db,
        "update",
        "settings",
        "main",
        "",
        "updated application settings",
        "",
    )
    .await
    {
        tracing::warn!(error = %e, "failed to write audit log");
    }

    let mut result = settings;
    inject_builtin_registry(&state, &mut result);
    result
        .endpoints
        .get_or_insert_with(EndpointSettings::default);
    result
        .observability
        .get_or_insert_with(ObservabilitySettings::default);
    result
        .mcp_tuning
        .guardrails
        .get_or_insert_with(McpGuardrails::default);
    mask_secrets(&mut result, &public_plugin_config_keys(&state).await);

    Ok(Json(result))
}

/// Validate and normalize `incoming.mcp_tuning.guardrails` against
/// `stored`. A missing block keeps the stored one; the defaults are stored
/// as no block. Returns the settings that changed.
pub fn apply_guardrail_update(
    incoming: &mut DeckwatchSettings,
    stored: &DeckwatchSettings,
) -> Result<Vec<GuardrailChange>, AppError> {
    let before = stored.mcp_tuning.effective_guardrails();
    let after = match incoming.mcp_tuning.guardrails.take() {
        None => before.clone(),
        Some(requested) => requested.validated().map_err(AppError::BadRequest)?,
    };
    let changes = McpGuardrails::changes(&before, &after);
    incoming.mcp_tuning.guardrails = (after != McpGuardrails::default()).then_some(after);
    Ok(changes)
}

/// One setting of the `observability` block changed by a settings PUT: an
/// OTLP endpoint or the Grafana link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservabilityChange {
    /// The setting's name, such as `observability.otlp_endpoint`.
    pub setting: &'static str,
    /// Stored value before ("" = not set).
    pub from: String,
    /// Stored value after ("" = not set).
    pub to: String,
    /// deckwatch reads the setting when it starts (the OTLP endpoints).
    pub on_restart: bool,
}

impl ObservabilityChange {
    /// Audit-log text.
    pub fn describe(&self) -> String {
        let show = |v: &str| {
            if v.is_empty() {
                "not set".to_string()
            } else {
                v.to_string()
            }
        };
        let changed = format!(
            "{} changed from {} to {}",
            self.setting,
            show(&self.from),
            show(&self.to)
        );
        if self.on_restart {
            format!("{changed}; deckwatch's own telemetry uses it after a restart")
        } else {
            changed
        }
    }
}

/// Validate and normalize `incoming.observability` against `stored`. A
/// missing block keeps the stored one. Returns the settings that changed.
pub fn apply_observability_update(
    incoming: &mut DeckwatchSettings,
    stored: &DeckwatchSettings,
) -> Result<Vec<ObservabilityChange>, AppError> {
    let before = stored.observability.clone().unwrap_or_default();
    let after = match incoming.observability.take() {
        None => before.clone(),
        Some(requested) => requested.validated().map_err(AppError::BadRequest)?,
    };
    let changes = before
        .fields()
        .into_iter()
        .zip(after.fields())
        .filter(|((_, from, _), (_, to, _))| from != to)
        .map(
            |((setting, from, on_restart), (_, to, _))| ObservabilityChange {
                setting,
                from: from.to_string(),
                to: to.to_string(),
                on_restart,
            },
        )
        .collect();
    incoming.observability = (!after.is_empty()).then_some(after);
    Ok(changes)
}

/// One endpoint changed by a settings PUT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointChange {
    pub id: EndpointId,
    /// Stored value before ("" = default).
    pub from: String,
    /// Stored value after ("" = default).
    pub to: String,
}

impl EndpointChange {
    /// Audit-log text.
    pub fn describe(&self) -> String {
        let show = |v: &str| {
            if v.is_empty() {
                format!("the default ({})", self.id.default_url())
            } else {
                v.to_string()
            }
        };
        format!(
            "{} endpoint changed from {} to {}; stored credentials bound to the previous host \
             are not sent to the new one until they are re-entered",
            self.id.label(),
            show(&self.from),
            show(&self.to)
        )
    }
}

/// Validate and normalize `incoming.endpoints` against `stored`. A missing
/// `endpoints` keeps the stored value. Returns the endpoints that changed.
pub fn apply_endpoint_update(
    incoming: &mut DeckwatchSettings,
    stored: &DeckwatchSettings,
    policy: &EndpointPolicy,
) -> Result<Vec<EndpointChange>, AppError> {
    let before = stored.endpoints.clone().unwrap_or_default();
    let after = match incoming.endpoints.take() {
        None => before.clone(),
        Some(requested) => requested
            .validated(policy)
            .map_err(|e| AppError::BadRequest(e.to_string()))?,
    };
    let changes = EndpointId::ALL
        .iter()
        .filter(|id| before.get(**id) != after.get(**id))
        .map(|id| EndpointChange {
            id: *id,
            from: before.get(*id).to_string(),
            to: after.get(*id).to_string(),
        })
        .collect();
    incoming.endpoints = if after.is_default() {
        None
    } else {
        Some(after)
    };
    Ok(changes)
}

/// The region is interpolated into the Vertex AI and Bedrock host names, so
/// reject anything that is not a plain region name. Empty is left for the
/// call to report (the provider form may be half filled in).
fn validate_ai_provider_region(provider: &AiProviderConfig) -> Result<(), AppError> {
    let region = match provider {
        AiProviderConfig::VertexAi { region, .. } | AiProviderConfig::Bedrock { region, .. } => {
            region
        }
        AiProviderConfig::Native { .. } => return Ok(()),
    };
    if region.is_empty() {
        return Ok(());
    }
    crate::outbound::endpoints::validate_region(region)
        .map_err(|e| AppError::BadRequest(format!("AI provider: {e}")))
}

/// Give every stored credential that has no recorded binding the default
/// endpoint binding. Such credentials were saved before endpoints were
/// configurable, so the defaults are where they were meant to go. Returns
/// how many were updated.
pub fn bind_legacy_credentials(settings: &mut DeckwatchSettings) -> usize {
    let mut bound = 0;
    let mut bind = |secret: bool, binding: &mut Option<EndpointBinding>, ids: &[EndpointId]| {
        if secret && binding.is_none() {
            *binding = Some(EndpointBinding::defaults(ids));
            bound += 1;
        }
    };
    if let Some(creds) = &mut settings.credentials {
        bind(
            creds.anthropic_api_key.is_some(),
            &mut creds.anthropic_api_key_binding,
            ANTHROPIC_KEY_ENDPOINTS,
        );
        bind(
            creds.gcp_sa_key.is_some(),
            &mut creds.gcp_sa_key_binding,
            GCP_KEY_ENDPOINTS,
        );
    }
    for t in &mut settings.git_token_secrets {
        bind(
            t.encrypted_token.is_some(),
            &mut t.binding,
            GIT_TOKEN_ENDPOINTS,
        );
    }
    bound
}

/// Startup migration: record the default binding on credentials stored by
/// earlier versions. Best effort; until it succeeds, a missing binding is
/// treated the same way when the credential is used.
pub async fn bind_legacy_credentials_at_startup(state: &AppState) {
    let mut settings = load_settings_from_db(state).await;
    let count = bind_legacy_credentials(&mut settings);
    if count == 0 {
        return;
    }
    match upsert_settings_to_db(&state.db, &settings).await {
        Ok(()) => tracing::info!(
            count,
            "bound stored credentials to the default endpoints they were saved for"
        ),
        Err(e) => tracing::warn!(error = %e, "failed to record default credential bindings"),
    }
}

/// Settings for a background plugin fetch of `plugins`: the stored git
/// tokens (for private repos) and endpoints (GitHub download bases), read
/// fresh from the database.
pub async fn plugin_fetch_settings(
    state: &AppState,
    plugins: Vec<PluginConfig>,
) -> DeckwatchSettings {
    let stored = load_settings_from_db(state).await;
    DeckwatchSettings {
        git_token_secrets: stored.git_token_secrets,
        endpoints: stored.endpoints,
        plugins,
        ..Default::default()
    }
}

/// Return the current UTC time as a `DateTimeUtc`.
fn now_utc() -> sea_orm::entity::prelude::DateTimeUtc {
    use std::time::SystemTime;
    let d = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("system clock before UNIX epoch");
    sea_orm::entity::prelude::DateTimeUtc::from_timestamp(d.as_secs() as i64, d.subsec_nanos())
        .expect("timestamp out of range")
}

/// Upsert the entire settings blob into the `settings` table as a single
/// JSON value with key `"main"`.
pub async fn upsert_settings_to_db_pub(
    db: &sea_orm::DatabaseConnection,
    settings: &DeckwatchSettings,
) -> Result<(), sea_orm::DbErr> {
    upsert_settings_to_db(db, settings).await
}

async fn upsert_settings_to_db(
    db: &sea_orm::DatabaseConnection,
    settings: &DeckwatchSettings,
) -> Result<(), sea_orm::DbErr> {
    // Any credential still without a binding predates endpoint settings;
    // record the defaults it was saved for so the stored document says so.
    let mut settings = settings.clone();
    bind_legacy_credentials(&mut settings);
    let json_str = serde_json::to_string_pretty(&settings)
        .map_err(|e| sea_orm::DbErr::Custom(format!("JSON serialization failed: {e}")))?;
    let now = now_utc();

    let model = settings_entity::ActiveModel {
        key: Set(DB_SETTINGS_KEY.to_string()),
        value: Set(json_str),
        updated_at: Set(now),
    };

    // Try to find existing row first; insert or update accordingly.
    let existing = settings_entity::Entity::find_by_id(DB_SETTINGS_KEY)
        .one(db)
        .await?;

    if existing.is_some() {
        settings_entity::Entity::update(model).exec(db).await?;
    } else {
        settings_entity::Entity::insert(model).exec(db).await?;
    }

    Ok(())
}

/// If this deckwatch instance runs the embedded registry, prepend it to
/// the OCI registries list so it shows up first in the GitOps dialog.
/// De-duped by name so it isn't added twice if someone persisted it by
/// mistake (older frontend).
fn inject_builtin_registry(state: &AppState, settings: &mut DeckwatchSettings) {
    let Some(url) = state.registry_public_url.as_deref() else {
        return;
    };
    settings
        .oci_registries
        .retain(|r| r.name != DECKWATCH_REGISTRY_NAME);
    let entry = OciRegistry {
        name: DECKWATCH_REGISTRY_NAME.to_string(),
        url: url.to_string(),
        registry_type: "deckwatch".to_string(),
        builtin: true,
    };
    let mut merged = Vec::with_capacity(settings.oci_registries.len() + 1);
    merged.push(entry);
    merged.append(&mut settings.oci_registries);
    settings.oci_registries = merged;
}

fn parse_settings(cm: &ConfigMap) -> DeckwatchSettings {
    cm.data
        .as_ref()
        .and_then(|d| d.get(SETTINGS_KEY))
        .and_then(|s| serde_json::from_str::<DeckwatchSettings>(s).ok())
        .unwrap_or_default()
}

fn default_settings(state: &AppState) -> DeckwatchSettings {
    DeckwatchSettings {
        allowed_namespaces: state.allowed_namespaces.clone(),
        default_resource_limits: None,
        default_storage_class: None,
        auth: Some(AuthSettings::default()),
        notifications: Some(NotificationSettings::default()),
        git_repositories: Vec::new(),
        oci_registries: Vec::new(),
        git_token_secrets: Vec::new(),
        tracing: Some(TracingSettings::default()),
        observability: None,
        prometheus_enabled: true,
        ai_claude_enabled: true,
        ai_codex_enabled: true,
        agent_feedback_enabled: false,
        ai_provider: AiProviderConfig::default(),
        credentials: None,
        ingress_templates: Vec::new(),
        build_architectures: default_build_architectures(),
        build_settings: default_build_settings(),
        plugins: Vec::new(),
        marketplace_url: default_marketplace_url(),
        mcp_tuning: McpTuning::default(),
        endpoints: None,
    }
}

// ---- Credential management ----

/// Request body for `POST /api/settings/credentials`. The frontend sends
/// plaintext values; we encrypt them before persisting.
#[derive(Debug, Deserialize)]
pub struct SetCredentialsRequest {
    #[serde(default)]
    pub anthropic_api_key: Option<String>,
    #[serde(default)]
    pub gcp_sa_key: Option<String>,
}

/// Response returned after setting credentials -- mirrors what GET returns
/// (masked values, never the ciphertext, plus the endpoint bindings).
#[derive(Debug, Serialize)]
pub struct SetCredentialsResponse {
    pub anthropic_api_key: Option<String>,
    pub gcp_sa_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anthropic_api_key_binding: Option<EndpointBinding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gcp_sa_key_binding: Option<EndpointBinding>,
}

/// `POST /api/settings/credentials` -- encrypt and store API keys.
///
/// Only the keys present in the request body are updated; omitted keys are
/// left unchanged so the frontend can update one provider without clearing
/// the other. Sending an explicit empty string (`""`) clears that key.
///
/// Each saved key is bound to the endpoint origins configured right now
/// (`crate::outbound::binding`): changing an endpoint later does not let the
/// key follow it.
pub async fn set_credentials(
    State(state): State<AppState>,
    Json(req): Json<SetCredentialsRequest>,
) -> Result<Json<SetCredentialsResponse>, AppError> {
    if state.encryption_key.is_empty() {
        return Err(AppError::BadRequest(
            "DECKWATCH_ENCRYPTION_KEY is not set — cannot store encrypted credentials".to_string(),
        ));
    }

    let mut settings = load_settings_from_db(&state).await;
    let mut creds = settings.credentials.take().unwrap_or_default();
    let endpoints = settings.endpoints.clone().unwrap_or_default();
    let policy = crate::outbound::global().policy();
    let capture = |ids: &[EndpointId]| {
        EndpointBinding::capture(&endpoints, ids, &policy).map_err(|e| {
            AppError::BadRequest(format!(
                "cannot bind the credential to the configured endpoint, fix it first: {e}"
            ))
        })
    };

    // Anthropic API key.
    if let Some(raw) = &req.anthropic_api_key {
        if raw.is_empty() {
            creds.anthropic_api_key = None;
            creds.anthropic_api_key_binding = None;
        } else {
            let binding = capture(ANTHROPIC_KEY_ENDPOINTS)?;
            let encrypted = crate::crypto::encrypt(&state.encryption_key, raw)
                .map_err(|e| AppError::BadRequest(format!("encryption failed: {e}")))?;
            creds.anthropic_api_key = Some(encrypted);
            creds.anthropic_api_key_binding = Some(binding);
        }
    }

    // GCP service account key.
    if let Some(raw) = &req.gcp_sa_key {
        if raw.is_empty() {
            creds.gcp_sa_key = None;
            creds.gcp_sa_key_binding = None;
        } else {
            let binding = capture(GCP_KEY_ENDPOINTS)?;
            let encrypted = crate::crypto::encrypt(&state.encryption_key, raw)
                .map_err(|e| AppError::BadRequest(format!("encryption failed: {e}")))?;
            creds.gcp_sa_key = Some(encrypted);
            creds.gcp_sa_key_binding = Some(binding);
        }
    }

    let has_any = creds.anthropic_api_key.is_some() || creds.gcp_sa_key.is_some();
    settings.credentials = if has_any { Some(creds) } else { None };

    upsert_settings_to_db(&state.db, &settings)
        .await
        .map_err(|e| AppError::BadRequest(format!("failed to save credentials: {e}")))?;

    if let Err(e) = crate::audit::log_action(
        &state.db,
        "update",
        "settings",
        "credentials",
        "",
        "updated encrypted credentials",
        "",
    )
    .await
    {
        tracing::warn!(error = %e, "failed to write audit log for credential update");
    }

    // Return masked values.
    let resp = SetCredentialsResponse {
        anthropic_api_key: if settings
            .credentials
            .as_ref()
            .and_then(|c| c.anthropic_api_key.as_ref())
            .is_some()
        {
            Some("configured".to_string())
        } else {
            None
        },
        gcp_sa_key: if settings
            .credentials
            .as_ref()
            .and_then(|c| c.gcp_sa_key.as_ref())
            .is_some()
        {
            Some("configured".to_string())
        } else {
            None
        },
        anthropic_api_key_binding: settings
            .credentials
            .as_ref()
            .and_then(|c| c.anthropic_api_key_binding.clone()),
        gcp_sa_key_binding: settings
            .credentials
            .as_ref()
            .and_then(|c| c.gcp_sa_key_binding.clone()),
    };

    Ok(Json(resp))
}

pub async fn list_ingress_templates(
    State(state): State<AppState>,
) -> Result<Json<Vec<IngressTemplate>>, AppError> {
    let settings = load_settings_from_db(&state).await;
    Ok(Json(settings.ingress_templates))
}

pub async fn test_notification(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, AppError> {
    let client = NotificationClient::new(state);
    client
        .send_now(NotificationEvent::Test {
            source: "deckwatch settings page".to_string(),
        })
        .await
        .map_err(|e| AppError::BadRequest(format!("test notification failed: {e}")))?;
    Ok(Json(serde_json::json!({"status": "sent"})))
}

// ---- Git token secret management ----

#[derive(Debug, Deserialize)]
pub struct GitTokenSecretRequest {
    pub name: String,
    #[serde(default)]
    pub secret_name: Option<String>,
    pub token: String,
}

#[derive(Debug, Serialize)]
pub struct GitTokenSecretResponse {
    pub name: String,
    pub secret_name: String,
    pub namespace: String,
}

pub async fn put_git_token_secret(
    State(state): State<AppState>,
    Json(req): Json<GitTokenSecretRequest>,
) -> Result<Json<GitTokenSecretResponse>, AppError> {
    if req.name.is_empty() {
        return Err(AppError::BadRequest("display name is required".to_string()));
    }
    if req.token.is_empty() {
        return Err(AppError::BadRequest("token is required".to_string()));
    }

    let encrypted = crate::crypto::encrypt(&state.encryption_key, &req.token)
        .map_err(|e| AppError::BadRequest(format!("encryption failed: {e}")))?;

    let mut settings = load_settings_from_db(&state).await;
    // Bind the token to the GitHub endpoints configured now.
    let binding = EndpointBinding::capture(
        &settings.endpoints.clone().unwrap_or_default(),
        GIT_TOKEN_ENDPOINTS,
        &crate::outbound::global().policy(),
    )
    .map_err(|e| {
        AppError::BadRequest(format!(
            "cannot bind the token to the configured GitHub endpoints, fix them first: {e}"
        ))
    })?;
    let secret_name;
    if let Some(existing) = settings
        .git_token_secrets
        .iter_mut()
        .find(|e| e.name == req.name)
    {
        existing.encrypted_token = Some(encrypted);
        existing.binding = Some(binding);
        secret_name = existing.secret_name.clone();
    } else {
        secret_name = req.secret_name.unwrap_or_default();
        settings.git_token_secrets.push(GitTokenSecret {
            name: req.name.clone(),
            secret_name: secret_name.clone(),
            namespace: String::new(),
            encrypted_token: Some(encrypted),
            binding: Some(binding),
        });
    }
    upsert_settings_to_db(&state.db, &settings)
        .await
        .map_err(|e| AppError::BadRequest(format!("failed to save settings: {e}")))?;

    if let Err(e) = crate::audit::log_action(
        &state.db,
        "create",
        "git-token",
        &req.name,
        "",
        &format!("created/updated git token '{}'", req.name),
        "",
    )
    .await
    {
        tracing::warn!(error = %e, "failed to write audit log for git token");
    }

    Ok(Json(GitTokenSecretResponse {
        name: req.name,
        secret_name,
        namespace: String::new(),
    }))
}

pub async fn delete_git_token_secret(
    State(state): State<AppState>,
    Path(token_name): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let mut settings = load_settings_from_db(&state).await;
    let before = settings.git_token_secrets.len();
    settings.git_token_secrets.retain(|e| e.name != token_name);
    if settings.git_token_secrets.len() == before {
        return Err(AppError::NotFound(format!(
            "git token '{token_name}' not found"
        )));
    }
    upsert_settings_to_db(&state.db, &settings)
        .await
        .map_err(|e| AppError::BadRequest(format!("failed to save settings: {e}")))?;

    if let Err(e) = crate::audit::log_action(
        &state.db,
        "delete",
        "git-token",
        &token_name,
        "",
        &format!("deleted git token '{token_name}'"),
        "",
    )
    .await
    {
        tracing::warn!(error = %e, "failed to write audit log for git token secret deletion");
    }

    Ok(Json(serde_json::json!({"status": "deleted"})))
}

// ---- Outbound HTTP status ----

/// `GET /api/settings/outbound`: endpoint defaults and effective values,
/// credential bindings, and the deployment-level TLS / endpoint policy, for
/// the Settings page.
#[derive(Debug, Serialize)]
pub struct OutboundStatus {
    /// `DECKWATCH_ALLOW_INSECURE_ENDPOINTS`: http:// accepted for any host.
    pub allow_insecure_endpoints: bool,
    /// `DECKWATCH_EXTRA_CA_FILE`, when set.
    pub extra_ca: Option<ExtraCaStatus>,
    pub endpoints: Vec<EndpointStatus>,
    pub credentials: Vec<CredentialStatus>,
}

#[derive(Debug, Serialize)]
pub struct ExtraCaStatus {
    pub file: String,
    pub certificates: usize,
}

#[derive(Debug, Serialize)]
pub struct EndpointStatus {
    pub id: EndpointId,
    /// Field name in `endpoints`.
    pub setting: &'static str,
    pub label: &'static str,
    pub default: &'static str,
    /// Configured override ("" = default).
    pub value: String,
    /// Effective base URL (`{region}` left in place).
    pub effective: String,
    /// Host credentials are sent to (`host[:port]`, or the origin when it is
    /// not https).
    pub host: String,
    /// Set when the stored value is invalid under the current policy.
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CredentialStatus {
    /// `anthropic_api_key`, `gcp_sa_key` or `git_token:<name>`.
    pub credential: String,
    pub label: String,
    pub bindings: Vec<BindingStatus>,
    /// Every bound host matches the configured endpoint.
    pub usable: bool,
}

#[derive(Debug, Serialize)]
pub struct BindingStatus {
    pub endpoint: EndpointId,
    /// Host the credential was saved for.
    pub bound_host: String,
    /// Host the endpoint points at now.
    pub configured_host: String,
    pub matches: bool,
}

/// Compute [`OutboundStatus`] for `settings`.
pub fn outbound_status(
    settings: &DeckwatchSettings,
    http: &crate::outbound::OutboundHttp,
) -> OutboundStatus {
    let policy = http.policy();
    let endpoints = settings.endpoints.clone().unwrap_or_default();
    let resolved: BTreeMap<EndpointId, Result<Endpoint, String>> = EndpointId::ALL
        .iter()
        .map(|id| {
            (
                *id,
                endpoints.resolve(*id, &policy).map_err(|e| e.to_string()),
            )
        })
        .collect();

    let endpoint_rows = EndpointId::ALL
        .iter()
        .map(|id| {
            let (effective, host, error) = match &resolved[id] {
                Ok(ep) => (
                    ep.base().to_string(),
                    display_origin(ep.origin()).to_string(),
                    None,
                ),
                Err(e) => (String::new(), String::new(), Some(e.clone())),
            };
            EndpointStatus {
                id: *id,
                setting: id.setting_name(),
                label: id.label(),
                default: id.default_url(),
                value: endpoints.get(*id).to_string(),
                effective,
                host,
                error,
            }
        })
        .collect();

    let credential_row = |credential: String,
                          label: String,
                          binding: &Option<EndpointBinding>,
                          ids: &[EndpointId]| {
        let recorded = binding
            .clone()
            .unwrap_or_else(|| EndpointBinding::defaults(ids));
        let bindings: Vec<BindingStatus> = ids
            .iter()
            .map(|id| {
                let bound = recorded
                    .origin(*id)
                    .map(str::to_string)
                    .unwrap_or_else(|| Endpoint::default_for(*id).origin().to_string());
                let configured = resolved[id]
                    .as_ref()
                    .map(|ep| ep.origin().to_string())
                    .unwrap_or_default();
                BindingStatus {
                    endpoint: *id,
                    matches: bound == configured,
                    bound_host: display_origin(&bound).to_string(),
                    configured_host: display_origin(&configured).to_string(),
                }
            })
            .collect();
        CredentialStatus {
            credential,
            label,
            usable: bindings.iter().all(|b| b.matches),
            bindings,
        }
    };

    let mut credentials = Vec::new();
    if let Some(creds) = &settings.credentials {
        if creds.anthropic_api_key.is_some() {
            credentials.push(credential_row(
                "anthropic_api_key".to_string(),
                crate::anthropic::ANTHROPIC_API_KEY_LABEL.to_string(),
                &creds.anthropic_api_key_binding,
                ANTHROPIC_KEY_ENDPOINTS,
            ));
        }
        if creds.gcp_sa_key.is_some() {
            credentials.push(credential_row(
                "gcp_sa_key".to_string(),
                crate::anthropic::GCP_SA_KEY_LABEL.to_string(),
                &creds.gcp_sa_key_binding,
                GCP_KEY_ENDPOINTS,
            ));
        }
    }
    for t in &settings.git_token_secrets {
        if t.encrypted_token.is_some() {
            credentials.push(credential_row(
                format!("git_token:{}", t.name),
                format!("git token '{}'", t.name),
                &t.binding,
                GIT_TOKEN_ENDPOINTS,
            ));
        }
    }

    OutboundStatus {
        allow_insecure_endpoints: policy.allow_insecure,
        extra_ca: http.extra_ca().map(|b| ExtraCaStatus {
            file: b.path().display().to_string(),
            certificates: b.len(),
        }),
        endpoints: endpoint_rows,
        credentials,
    }
}

pub async fn get_outbound_status(
    State(state): State<AppState>,
) -> Result<Json<OutboundStatus>, AppError> {
    let settings = load_settings_from_db(&state).await;
    Ok(Json(outbound_status(&settings, crate::outbound::global())))
}

// ---- deckwatch's own telemetry ----

/// `GET /api/settings/observability`: where each signal of deckwatch's own
/// telemetry goes now and after a restart, and the notice about the retired
/// `tracing.otlp_endpoint`, for the Settings page.
#[derive(Debug, Serialize)]
pub struct ObservabilityStatus {
    /// Traces, metrics and logs, in that order.
    pub signals: Vec<ObservabilitySignal>,
    /// The saved settings send a signal somewhere other than where it goes
    /// now: deckwatch reads the endpoints at startup, so that takes a
    /// restart.
    pub restart_required: bool,
    /// Set while the retired `tracing.otlp_endpoint` is set and
    /// `observability.otlp_endpoint` isn't.
    pub retired_otlp_endpoint: Option<RetiredOtlpEndpoint>,
}

#[derive(Debug, Serialize)]
pub struct ObservabilitySignal {
    pub signal: Signal,
    /// What deckwatch exports the signal to now, as set up when it started.
    /// `None` until startup has read the settings.
    pub running: Option<SignalStatus>,
    /// What the environment and the saved settings ask for: deckwatch uses
    /// it from its next start.
    pub configured: SignalStatus,
}

/// The notice about the retired `tracing.otlp_endpoint`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RetiredOtlpEndpoint {
    /// The old value, credentials masked.
    pub value: String,
    pub message: String,
}

impl RetiredOtlpEndpoint {
    fn new(value: &str) -> RetiredOtlpEndpoint {
        let value = crate::redact::url(value);
        RetiredOtlpEndpoint {
            message: format!(
                "tracing.otlp_endpoint ({value}) is retired and deckwatch doesn't use it. Set \
                 observability.otlp_endpoint to your collector's OTLP/HTTP endpoint, such as \
                 http://otel-collector.observability:4318. The old value was an OTLP/gRPC \
                 endpoint (usually port 4317, where OTLP/HTTP is usually 4318), and it is not \
                 converted."
            ),
            value,
        }
    }
}

/// Compute [`ObservabilityStatus`]: `configured` from the `OTEL_*` variables
/// (read through `get`) and `settings`, `running` from what startup set up,
/// and `retired`, the value of `tracing.otlp_endpoint` if it is still set
/// ([`retired_otlp_endpoint`]).
pub fn observability_status(
    get: impl Fn(&str) -> Option<String>,
    settings: &DeckwatchSettings,
    running: Option<[SignalStatus; 3]>,
    retired: Option<&str>,
) -> ObservabilityStatus {
    let plan = Plan::resolve(get, &settings.observability.clone().unwrap_or_default());
    let signals: Vec<ObservabilitySignal> = plan
        .all()
        .iter()
        .enumerate()
        .map(|(i, configured)| ObservabilitySignal {
            signal: configured.signal,
            running: running.as_ref().map(|r| r[i].clone()),
            configured: configured.status(),
        })
        .collect();
    let restart_required = signals.iter().any(|s| {
        s.running.as_ref().is_some_and(|running| {
            running.source != s.configured.source || running.endpoint != s.configured.endpoint
        })
    });
    ObservabilityStatus {
        signals,
        restart_required,
        retired_otlp_endpoint: retired.map(RetiredOtlpEndpoint::new),
    }
}

pub async fn get_observability_status(
    State(state): State<AppState>,
) -> Result<Json<ObservabilityStatus>, AppError> {
    let settings = load_settings_from_db(&state).await;
    let retired = retired_otlp_endpoint(&state, &settings).await;
    Ok(Json(observability_status(
        |name| std::env::var(name).ok(),
        &settings,
        crate::telemetry::global().map(|t| t.running()),
        retired.as_deref(),
    )))
}

/// The retired `tracing.otlp_endpoint`, while it is still set and
/// `observability.otlp_endpoint` isn't. Stored settings first, then the
/// settings ConfigMap, where the chart renders `settings.defaults.tracing`
/// and where the trace viewer reads its settings from.
pub async fn retired_otlp_endpoint(
    state: &AppState,
    settings: &DeckwatchSettings,
) -> Option<String> {
    let set = |value: &str| Some(value.trim().to_string()).filter(|v| !v.is_empty());
    if settings
        .observability
        .as_ref()
        .and_then(|o| set(&o.otlp_endpoint))
        .is_some()
    {
        return None;
    }
    if let Some(value) = settings
        .tracing
        .as_ref()
        .and_then(|t| set(&t.otlp_endpoint))
    {
        return Some(value);
    }
    let from_configmap = crate::handlers::tracing_handler::load_tracing_settings(state).await;
    set(&from_configmap.otlp_endpoint)
}

/// At startup, log the notice about the retired `tracing.otlp_endpoint`
/// when it applies.
pub async fn warn_about_retired_otlp_endpoint(state: &AppState, settings: &DeckwatchSettings) {
    if let Some(value) = retired_otlp_endpoint(state, settings).await {
        tracing::warn!("{}", RetiredOtlpEndpoint::new(&value).message);
    }
}

#[cfg(test)]
#[path = "settings_tests.rs"]
mod settings_tests;
