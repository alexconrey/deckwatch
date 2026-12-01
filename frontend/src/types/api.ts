export interface DeploymentSummary {
  name: string;
  namespace: string;
  image: string;
  replicas: ReplicaCounts;
  status: DeploymentPhase;
  created_at: string | null;
  labels: Record<string, string>;
  resource_requests?: ResourceSpec | null;
}

export interface NodeSelectorRequirement {
  key: string;
  operator: "In" | "NotIn" | "Exists" | "DoesNotExist";
  values: string[];
}

export interface NodeSelectorTerm {
  match_expressions: NodeSelectorRequirement[];
}

export interface PreferredNodeTerm {
  weight: number;
  match_expressions: NodeSelectorRequirement[];
}

export interface NodeAffinityConfig {
  required: NodeSelectorTerm[];
  preferred: PreferredNodeTerm[];
}

export interface DeploymentDetail extends DeploymentSummary {
  annotations: Record<string, string>;
  conditions: DeploymentCondition[];
  env: EnvVar[];
  command: string[];
  args: string[];
  resource_limits: ResourceSpec | null;
  resource_requests: ResourceSpec | null;
  liveness_probe: ProbeConfig | null;
  readiness_probe: ProbeConfig | null;
  startup_probe: ProbeConfig | null;
  pod_labels: Record<string, string>;
  pod_annotations: Record<string, string>;
  node_selector: Record<string, string>;
  node_affinity: NodeAffinityConfig | null;
}

export interface ProbeConfig {
  probe_type: string;
  path: string | null;
  port: number | null;
  command: string[] | null;
  initial_delay_seconds: number | null;
  period_seconds: number | null;
  timeout_seconds: number | null;
  failure_threshold: number | null;
  success_threshold: number | null;
}

export interface DeploymentDetailResponse extends DeploymentDetail {
  pods: PodSummary[];
  ingresses: IngressSummary[];
  /** What the plugins that ran on a create or update reported. */
  plugin_events?: PluginEventReport[];
}

// --- Plugin events ---

/** Severity of a plugin event. The backend reports unknown ones as warnings. */
export type PluginEventSeverity = "info" | "warning" | "error";

/** A Kubernetes object named by a plugin (always in the app's namespace). */
export interface KubernetesObjectRef {
  api_version: string;
  kind: string;
  name: string;
}

/**
 * A notice, warning or error from a plugin call, as returned by the API.
 * Mirrors `plugin_events::PluginEventReport` (a flattened `PluginEvent`).
 * All text is plugin-supplied: render it as text, never as HTML.
 */
export interface PluginEventReport {
  /** Configured plugin name. */
  plugin: string;
  /** The call that reported it: fetch, metadata, apply, provision, deprovision. */
  export: string;
  severity: PluginEventSeverity;
  /** `<plugin>.<code>`, or a host code such as `plugin.trap`. */
  code: string;
  message: string;
  resource_id?: string;
  object?: KubernetesObjectRef;
  retryable: boolean;
  hint?: string;
  trace_id?: string;
}

export interface ReplicaCounts {
  desired: number;
  ready: number;
  available: number;
  updated: number;
}

export type DeploymentPhase =
  | "available"
  | "progressing"
  | "degraded"
  | "failed"
  | "scaled_to_zero";

export interface DeploymentCondition {
  condition_type: string;
  status: string;
  reason: string | null;
  message: string | null;
  last_transition: string | null;
}

export interface EnvVar {
  name: string;
  value: string | null;
}

export interface ResourceSpec {
  cpu: string | null;
  memory: string | null;
}

export interface PodCondition {
  condition_type: string;
  status: boolean;
  reason: string | null;
  message: string | null;
}

export interface PodSummary {
  name: string;
  phase: string;
  ready: boolean;
  restart_count: number;
  node: string | null;
  started_at: string | null;
  conditions: PodCondition[];
  container_statuses: ContainerStatusSummary[];
  oom_killed?: boolean;
}

export interface ContainerStatusSummary {
  name: string;
  ready: boolean;
  restart_count: number;
  state: string;
  state_reason: string | null;
  image: string;
  oom_killed?: boolean;
}

export interface ProbeInput {
  probe_type: string;
  path?: string;
  port?: number;
  command?: string[];
  initial_delay_seconds?: number;
  period_seconds?: number;
  timeout_seconds?: number;
  failure_threshold?: number;
  success_threshold?: number;
}

export interface ContainerPortInput {
  port: number;
  name?: string;
  protocol?: string;
}

export interface CreateDeploymentRequest {
  name: string;
  image: string;
  replicas?: number;
  // `port` is kept for backward compatibility with older clients and templates;
  // new code should populate `ports` instead.
  port?: number;
  ports?: ContainerPortInput[];
  env?: { name: string; value: string }[];
  labels?: Record<string, string>;
  // The Deployment's own annotations (`metadata.annotations`), which plugins
  // read to decide whether to act; set before the plugins run.
  annotations?: Record<string, string>;
  command?: string[];
  args?: string[];
  resource_limits?: ResourceSpec;
  resource_requests?: ResourceSpec;
  liveness_probe?: ProbeInput;
  readiness_probe?: ProbeInput;
  startup_probe?: ProbeInput;
}

export interface UpdateDeploymentRequest {
  image?: string;
  replicas?: number;
  port?: number;
  ports?: ContainerPortInput[];
  env?: { name: string; value: string }[];
  command?: string[];
  args?: string[];
  // Replaced together; leave both out to keep the container's resources.
  resource_limits?: ResourceSpec;
  resource_requests?: ResourceSpec;
  liveness_probe?: ProbeInput;
  readiness_probe?: ProbeInput;
  startup_probe?: ProbeInput;
  // Changes to the Deployment's own annotations, which plugins read: a value
  // adds or replaces the key, `null` removes it, and keys left out are kept.
  annotations?: Record<string, string | null>;
  pod_labels?: Record<string, string>;
  // The pod template's annotations, which plugins don't read. Replaces them all.
  pod_annotations?: Record<string, string>;
  node_selector?: Record<string, string>;
  node_affinity?: NodeAffinityConfig;
}

export interface DeploymentListResponse {
  deployments: DeploymentSummary[];
}

export interface NamespaceListResponse {
  namespaces: string[];
}

export interface CreateNamespaceRequest {
  name: string;
  labels?: Record<string, string>;
}

export interface CreateNamespaceResponse {
  name: string;
  created_at: string | null;
  labels: Record<string, string>;
}

// --- Ingress types ---

export interface IngressSummary {
  name: string;
  namespace: string;
  hosts: string[];
  ingress_class: string | null;
  created_at: string | null;
  labels: Record<string, string>;
  addresses: string[];
}

export interface IngressDetail extends IngressSummary {
  rules: IngressRuleSummary[];
  tls: IngressTlsSummary[];
  annotations: Record<string, string>;
}

export interface IngressRuleSummary {
  host: string | null;
  paths: IngressPathSummary[];
}

export interface IngressPathSummary {
  path: string;
  path_type: string;
  service_name: string;
  service_port: number;
}

export interface IngressTlsSummary {
  hosts: string[];
  secret_name: string | null;
}

export interface CreateIngressRequest {
  name: string;
  host?: string;
  paths: {
    path: string;
    path_type?: string;
    service_name: string;
    service_port: number;
  }[];
  ingress_class?: string;
  annotations?: Record<string, string>;
  tls?: { hosts: string[]; secret_name?: string }[];
  template?: string;
}

export interface IngressListResponse {
  ingresses: IngressSummary[];
}

export interface IngressTemplate {
  name: string;
  ingress_class: string | null;
  annotations: Record<string, string>;
  is_default: boolean;
}

// --- IngressClass types ---

export interface IngressClassParametersRef {
  api_group: string | null;
  kind: string;
  name: string;
  namespace: string | null;
  scope: string | null;
}

export interface IngressClassSummary {
  name: string;
  controller: string;
  is_default: boolean;
  parameters: IngressClassParametersRef | null;
}

export interface IngressClassListResponse {
  ingress_classes: IngressClassSummary[];
}

export interface CreateIngressClassRequest {
  name: string;
  controller: string;
  is_default?: boolean;
  parameters?: CreateIngressClassParametersRef | null;
}

export interface CreateIngressClassParametersRef {
  api_group?: string | null;
  kind: string;
  name: string;
  namespace?: string | null;
  scope?: string | null;
}

// --- GitOps types ---

export interface GitOpsConfig {
  repo_url: string;
  branch: string;
  token_secret: string;
  git_auth_user: string;
  dockerfile_path: string;
  docker_context: string;
  ecr_repository: string;
  oci_repository?: string;
  include_paths: string[];
  exclude_paths: string[];
  poll_interval_seconds: number;
  webhook_enabled: boolean;
  webhook_secret_configured?: boolean;
}

export interface GitOpsStatus {
  enabled: boolean;
  config: GitOpsConfig | null;
  last_commit_sha: string | null;
  last_build_status: "success" | "failed" | "building" | "pending" | null;
  last_build_job: string | null;
  last_build_time: string | null;
  last_build_error: string | null;
}

export interface GitOpsConfigRequest {
  repo_url: string;
  branch?: string;
  token_secret: string;
  git_auth_user?: string;
  dockerfile_path?: string;
  docker_context?: string;
  ecr_repository?: string;
  oci_repository?: string;
  include_paths?: string[];
  exclude_paths?: string[];
  poll_interval_seconds?: number;
  webhook_enabled?: boolean;
  webhook_secret?: string;
}

export interface BuildSummary {
  job_name: string;
  commit_sha: string;
  status: string;
  started_at: string | null;
  completed_at: string | null;
  image_tag: string;
}

export interface BuildListResponse {
  builds: BuildSummary[];
}

// --- CronJob types ---

export interface CronJobSummary {
  name: string;
  namespace: string;
  schedule: string;
  suspend: boolean;
  active_count: number;
  last_schedule_time: string | null;
  created_at: string | null;
  labels: Record<string, string>;
}

export interface CronJobListResponse {
  cronjobs: CronJobSummary[];
}

export interface CronJobDetailResponse extends CronJobSummary {}

// --- Node types ---

export interface NodeConditionSummary {
  condition_type: string;
  status: string;
  reason: string | null;
  message: string | null;
  last_transition: string | null;
}

export interface NodeSummary {
  name: string;
  status: string;
  roles: string[];
  cpu_capacity: string | null;
  memory_capacity: string | null;
  cpu_allocatable: string | null;
  memory_allocatable: string | null;
  os_image: string | null;
  kernel_version: string | null;
  kubelet_version: string | null;
  conditions: NodeConditionSummary[];
  created_at: string | null;
}

export interface NodeListResponse {
  nodes: NodeSummary[];
}

// --- StorageClass types ---

export interface StorageClassSummary {
  name: string;
  provisioner: string;
  reclaim_policy: string | null;
  volume_binding_mode: string | null;
  allow_volume_expansion: boolean;
  is_default: boolean;
  mount_options: string[] | null;
  parameters: Record<string, string> | null;
}

export interface StorageClassListResponse {
  storage_classes: StorageClassSummary[];
}

export interface CreateStorageClassRequest {
  name: string;
  provisioner: string;
  reclaim_policy?: string;
  volume_binding_mode?: string;
  allow_volume_expansion?: boolean;
  mount_options?: string[];
  parameters?: Record<string, string>;
  is_default?: boolean;
}

// --- Probe update ---

export interface UpdateProbesRequest {
  liveness_probe?: ProbeInput | null;
  readiness_probe?: ProbeInput | null;
  startup_probe?: ProbeInput | null;
}

// --- Custom sidecar containers ---

export interface AddContainerRequest {
  name: string;
  image: string;
  port?: number;
  env?: { name: string; value: string }[];
  command?: string[];
  args?: string[];
  resource_limits?: ResourceSpec;
  resource_requests?: ResourceSpec;
}

// --- AI Diagnostics types ---

export type DiagAgent = "claude" | "codex";

export type DiagStatus = "pending" | "running" | "succeeded" | "failed";

export interface DiagnoseRequest {
  pod_name: string;
  container?: string;
  logs: string;
  agent: DiagAgent;
}

export interface DiagnoseResponse {
  job_name: string;
  status: DiagStatus;
  agent: DiagAgent;
}

export interface DiagnosticStatusResponse {
  job_name: string;
  status: DiagStatus;
  agent: DiagAgent | null;
  source_pod: string | null;
  started_at: string | null;
  completed_at: string | null;
  message: string | null;
}

export interface DiagnosticResultResponse {
  job_name: string;
  status: DiagStatus;
  output: string;
}

// --- Templates ---

export type TemplateCategory =
  | "web_app"
  | "worker"
  | "cron_job"
  | "static_site";

export interface DeploymentTemplate {
  builtin?: boolean;
  id: string;
  name: string;
  description: string;
  icon: string;
  category: TemplateCategory;
  // Server returns a superset of CreateDeploymentRequest keys pre-filled.
  // We keep it as a Partial so extra hints (like a target port for a probe)
  // don't fail the type check.
  payload: Partial<CreateDeploymentRequest> & Record<string, unknown>;
}

export interface TemplateListResponse {
  templates: DeploymentTemplate[];
}

// --- Rollout history ---

export interface RevisionSummary {
  revision: number;
  replica_set_name: string;
  image: string;
  replicas: number;
  ready_replicas: number;
  created_at: string | null;
  change_cause: string | null;
  is_current: boolean;
}

export interface HistoryResponse {
  revisions: RevisionSummary[];
}

export interface RollbackRequest {
  revision: number;
}

// --- Validation ---

export interface ValidateResponse {
  ok: boolean;
  errors: string[];
}

// --- Clone ---

export interface CloneRequest {
  target_namespace: string;
  new_name?: string;
  overwrite?: boolean;
}

export interface CloneResponse extends DeploymentDetailResponse {
  source_namespace: string;
  source_name: string;
  target_namespace: string;
  target_name: string;
}


// --- AI Provider Config ---

export type AiProviderType = "native" | "vertex_ai" | "bedrock";

export interface AiProviderConfig {
  type: AiProviderType;
  api_key_secret?: string;
  project_id?: string;
  region?: string;
  sa_key_secret?: string;
  model_id?: string;
}

// --- Settings ---

export interface ResourceDefaults {
  cpu_request: string | null;
  memory_request: string | null;
  cpu_limit: string | null;
  memory_limit: string | null;
}

export interface AuthSettings {
  enabled: boolean;
  tenant_id: string;
  client_id: string;
  redirect_uri?: string;
  scopes?: string;
}

export interface NotificationSettings {
  enabled: boolean;
  webhook_url: string;
  event_types?: string[];
  namespaces?: string[];
}

export interface EncryptedCredentials {
  anthropic_api_key: string | null;
  gcp_sa_key: string | null;
  /** Endpoint origins recorded when the key was saved (server-managed). */
  anthropic_api_key_binding?: EndpointBinding | null;
  gcp_sa_key_binding?: EndpointBinding | null;
}

export interface SetCredentialsRequest {
  anthropic_api_key?: string;
  gcp_sa_key?: string;
}

export interface SetCredentialsResponse {
  anthropic_api_key: string | null;
  gcp_sa_key: string | null;
  anthropic_api_key_binding?: EndpointBinding;
  gcp_sa_key_binding?: EndpointBinding;
}

// --- Outbound endpoints and credential bindings ---

/** Upstream endpoints operators can override (src/outbound/endpoints.rs). */
export type EndpointId =
  | "anthropic_api"
  | "vertex_token"
  | "vertex_api"
  | "bedrock"
  | "github_api"
  | "github_web"
  | "github_raw";

/**
 * Endpoint overrides stored in settings. Empty string = the default
 * (GET /api/settings/outbound lists the defaults). `{region}` may appear in
 * the host of `vertex_api_base` and `bedrock_endpoint`.
 */
export interface EndpointSettings {
  anthropic_api_base: string;
  vertex_token_url: string;
  vertex_api_base: string;
  bedrock_endpoint: string;
  github_api_base: string;
  github_web_base: string;
  github_raw_base: string;
}

/** Origins (`scheme://host[:port]`) a stored credential may be sent to. */
export type EndpointBinding = Partial<Record<EndpointId, string>>;

/** GET /api/settings/outbound */
export interface OutboundStatus {
  /** DECKWATCH_ALLOW_INSECURE_ENDPOINTS: http:// accepted for any host. */
  allow_insecure_endpoints: boolean;
  /** DECKWATCH_EXTRA_CA_FILE, when set. */
  extra_ca: { file: string; certificates: number } | null;
  endpoints: EndpointStatus[];
  credentials: CredentialStatus[];
}

export interface EndpointStatus {
  id: EndpointId;
  /** Field name in EndpointSettings. */
  setting: keyof EndpointSettings;
  label: string;
  default: string;
  /** Configured override ("" = default). */
  value: string;
  /** Effective base URL ({region} left in place). */
  effective: string;
  /** host[:port] credentials are sent to (full origin when not https). */
  host: string;
  /** Set when the stored value is invalid under the current policy. */
  error: string | null;
}

export interface CredentialStatus {
  /** "anthropic_api_key", "gcp_sa_key" or "git_token:<name>". */
  credential: string;
  label: string;
  bindings: BindingStatus[];
  /** Every bound host matches the configured endpoint. */
  usable: boolean;
}

export interface BindingStatus {
  endpoint: EndpointId;
  bound_host: string;
  configured_host: string;
  matches: boolean;
}

// --- deckwatch's own telemetry (src/telemetry/endpoints.rs) ---

/**
 * Where deckwatch sends its own traces, log lines and metrics over OTLP/HTTP,
 * and the Grafana the MCP activity page links to (`observability` in the
 * settings document). The OTLP endpoints are read at startup: a change
 * applies when deckwatch restarts, and an OTEL_EXPORTER_OTLP_*ENDPOINT
 * variable wins, per signal. The Grafana link applies at once. "" = not set.
 */
export interface ObservabilitySettings {
  /** OTLP/HTTP base URL of a collector, for traces and logs; /v1/traces and /v1/logs are appended. */
  otlp_endpoint: string;
  /** Full URL of an OTLP metrics receiver (Prometheus: /api/v1/otlp/v1/metrics), used as is. */
  otlp_metrics_endpoint: string;
  /** Base URL of the Grafana with deckwatch's dashboards. */
  grafana_url: string;
  /** The MCP dashboard's uid in that Grafana; "" = deckwatch-mcp, the bundled dashboard's. */
  grafana_mcp_dashboard_uid: string;
}

export type OtlpSignal = "traces" | "metrics" | "logs";

/** Where a signal's endpoint comes from. */
export type OtlpSource = "env" | "settings" | "unset";

export interface OtlpSignalExport {
  source: OtlpSource;
  /** Where the signal is sent, credentials masked; "" when unset. */
  endpoint: string;
  /** The environment variable or setting the endpoint comes from. */
  from: string | null;
  exported: boolean;
  /** Why it isn't exported although it has an endpoint. */
  reason: string | null;
}

export interface OtlpSignalStatus {
  signal: OtlpSignal;
  /** What deckwatch exports to now, as set up at startup. */
  running: OtlpSignalExport | null;
  /** What the environment and the saved settings ask for: used from the next start. */
  configured: OtlpSignalExport;
}

/** GET /api/settings/observability */
export interface ObservabilityStatus {
  /** Traces, metrics and logs, in that order. */
  signals: OtlpSignalStatus[];
  /** The saved settings send a signal somewhere else: deckwatch must restart. */
  restart_required: boolean;
  /** Set while the retired tracing.otlp_endpoint is set and otlp_endpoint isn't. */
  retired_otlp_endpoint: { value: string; message: string } | null;
}

export type PluginSourceType = "github" | "url";

export interface PluginSourceGithub {
  type: "github";
  repo: string;
  ref: string;
  path: string;
  use_release: boolean;
}

export interface PluginSourceUrl {
  type: "url";
  url: string;
}

export type PluginSource = PluginSourceGithub | PluginSourceUrl;

export interface PluginConfig {
  name: string;
  enabled: boolean;
  source: PluginSource;
  token_secret?: string | null;
  /** Hosts the plugin can reach via extism's HTTP host function. */
  allowed_hosts: string[];
  /** Operator-supplied key-value config injected into the plugin's extism namespace. */
  config: Record<string, string>;
  /** Env var names to read from the deckwatch pod environment and inject into
   *  the plugin config at invocation time, overriding any same-named config entry.
   *  Use for credentials that are already mounted as pod env vars (e.g. from a
   *  Kubernetes Secret) so they don't need to be stored in settings. */
  inherit_env_keys: string[];
  /** Map of config_key → env_var_holding_file_path. Deckwatch reads the file
   *  and injects its content as the config key. Cloud-agnostic: the plugin
   *  decides what to do with the content (e.g. STS token exchange). */
  inherit_env_file_keys: Record<string, string>;
  /** Expected SHA-256 hex digest of the fetched WASM binary. When set, deckwatch
   *  verifies the digest after download and rejects the binary on mismatch.
   *  Populated automatically when installing from the marketplace catalog if the
   *  catalog entry provides a checksum. */
  sha256?: string | null;
  mcp_tuning?: Record<string, string>;
}

export interface DeckwatchSettings {
  allowed_namespaces: string[];
  default_resource_limits: ResourceDefaults | null;
  auth: AuthSettings | null;
  notifications: NotificationSettings | null;
  git_repositories: GitRepository[];
  oci_registries: OciRegistry[];
  git_token_secrets: GitTokenSecret[];
  prometheus_enabled?: boolean;
  ai_claude_enabled?: boolean;
  ai_codex_enabled?: boolean;
  agent_feedback_enabled?: boolean;
  ai_provider?: AiProviderConfig;
  cost?: CostSettings | null;
  tracing?: TracingSettings | null;
  credentials?: EncryptedCredentials | null;
  default_storage_class?: string | null;
  ingress_templates?: IngressTemplate[];
  plugins?: PluginConfig[];
  mcp_tuning?: McpTuning;
  marketplace_url?: string;
  /** Always present on GET; omit on PUT to keep the stored endpoints. */
  endpoints?: EndpointSettings;
  /** Always present on GET; omit on PUT to keep the stored endpoints. */
  observability?: ObservabilitySettings;
}

// --- Agent Feedback types ---

export type AgentFeedbackCategory =
  | "missing_tool"
  | "mcp_tuning"
  | "workflow"
  | "documentation"
  | "other";

export type AgentFeedbackStatus =
  | "pending"
  | "reviewed"
  | "actioned"
  | "dismissed";

export interface AgentFeedbackItem {
  id: string;
  created_at: string;
  category: AgentFeedbackCategory;
  summary: string;
  detail: string;
  suggested_tool_name: string | null;
  suggested_prompt: string | null;
  status: AgentFeedbackStatus;
  reviewed_at: string | null;
}

export interface AgentFeedbackListResponse {
  items: AgentFeedbackItem[];
}

export interface UpdateAgentFeedbackStatusRequest {
  status: AgentFeedbackStatus;
}

export interface McpTuning {
  global?: string;
  namespaces?: string;
  deployments?: string;
  applications?: string;
  gitops?: string;
  ingresses?: string;
  pods?: string;
  secrets?: string;
  nodes?: string;
  storage?: string;
  plugins?: string;
  /** GET always returns it; a PUT that omits it keeps the stored value. */
  guardrails?: McpGuardrails;
}

export type WorkloadPolicyMode = "restrictive" | "permissive";

/**
 * Settings → MCP Tuning → Kubernetes tool guardrails (`mcp_tuning.guardrails`):
 * the switches of the embedded mcp-k8s tools. Field names are mcp-k8s's.
 */
export interface McpGuardrails {
  /** "restrictive" (default): mcp-k8s's workload policy; "permissive": every workload guardrail off. */
  workload_policy: WorkloadPolicyMode;
  /** Rules the restrictive policy lets through, by mcp-k8s field name (e.g. "allow_load_balancer"). */
  exceptions: string[];
  /** API groups create_/update_custom_resource may write ("*": any). Empty refuses custom resource writes. */
  allowed_custom_resource_groups: string[];
  /** approve_csr may approve system:masters and other system: identities. */
  allow_privileged_csr: boolean;
  /** apply_manifest is listed and served (default true). It bypasses the workload guardrails. */
  apply_manifest_enabled: boolean;
  /** get_secret may return values and get_resource_json a Secret's data (default false). */
  secret_decode_enabled: boolean;
  /** The typed create tools fill in runAsNonRoot and friends (default true). */
  secure_defaults: boolean;
}

export interface CostSettings {
  cost_per_cpu_hour: number | null;
  cost_per_gb_hour: number | null;
  currency: string;
}

export interface TracingSettings {
  query_url: string;
  ui_url: string;
  // "tempo" | "jaeger": which deep-link template traceUrlFor() uses.
  backend_kind?: string;
}

// --- Application types ---

export type ApplicationHealth = "healthy" | "degraded" | "unhealthy" | "empty";

export interface ApplicationGitConfig {
  repo_url: string;
  branch?: string;
  token_secret?: string;
}

export interface ApplicationSummary {
  name: string;
  namespace: string;
  description: string;
  created_at: string | null;
  deployment_count: number;
  cronjob_count: number;
  health: ApplicationHealth;
  gitops_enabled: boolean;
}

export interface ApplicationDetail {
  name: string;
  namespace: string;
  description: string;
  created_at: string | null;
  updated_at: string | null;
  git: ApplicationGitConfig | null;
  deployments: DeploymentSummary[];
  cronjobs: CronJobSummary[];
  health: ApplicationHealth;
}

/** Response of application create. */
export interface ApplicationCreateResponse extends ApplicationDetail {
  /** What the plugins that ran on the starter Deployment reported. */
  plugin_events?: PluginEventReport[];
}

export interface ApplicationListResponse {
  applications: ApplicationSummary[];
}

export interface CreateApplicationRequest {
  name: string;
  description?: string;
  git?: ApplicationGitConfig;
  create_deployment?: boolean;
  template_id?: string;
}

export interface UpdateApplicationRequest {
  description?: string;
  git?: ApplicationGitConfig;
}

export interface AddMemberRequest {
  kind: string;
  resource_name: string;
}

// --- The application's Observability section (src/handlers/app_observability.rs) ---

/** One extra resource attribute; the value is already percent-encoded. */
export interface ResourceAttribute {
  key: string;
  value: string;
}

/** OpenTelemetry injection settings of one application (off by default). */
export interface OtelInjectionSettings {
  enabled: boolean;
  /** OTEL_SERVICE_NAME for every workload; null: each workload's own name. */
  service_name: string | null;
  /** Added to OTEL_RESOURCE_ATTRIBUTES after the attributes deckwatch sets. */
  resource_attributes: ResourceAttribute[];
}

export type InjectionState = "injected" | "pending" | "off" | "foreign";

export type InjectedWorkloadKind = "Deployment" | "StatefulSet" | "CronJob";

export interface WorkloadInjection {
  kind: InjectedWorkloadKind;
  name: string;
  /** The primary container, which gets the variables. */
  container: string | null;
  /**
   * injected: carries what it should; pending: the reconciler patches it
   * within seconds; foreign: another deckwatch database set its variables.
   */
  state: InjectionState;
  /** The variables deckwatch has set on it. */
  injected: string[];
  /** Variables deckwatch leaves to the workload, which sets them itself. */
  kept: string[];
  /** It sets an OTLP endpoint itself: deckwatch only sets its service name and resource attributes. */
  exports_itself: boolean;
}

export interface SignalDestination {
  signal: OtlpSignal;
  /** Where the signal goes; null: turned off (OTEL_<SIGNAL>_EXPORTER=none). */
  endpoint: string | null;
}

export interface ApplicationOpenTelemetry extends OtelInjectionSettings {
  /** The endpoints workloads get, from Settings → Observability; null: not set. */
  otlp_endpoint: string | null;
  otlp_metrics_endpoint: string | null;
  signals: SignalDestination[];
  workloads: WorkloadInjection[];
  workloads_error: string | null;
}

/** A Deployment's PodMonitor, or the defaults it would get. */
export interface DeploymentMonitor {
  deployment: string;
  enabled: boolean;
  /** The PodMonitor's name. */
  name: string;
  port: string;
  path: string;
  interval: string;
}

export interface ApplicationPrometheus {
  /** Prometheus monitoring is on in Settings and the PodMonitor CRD is installed. */
  available: boolean;
  unavailable_reason: string | null;
  deployments: DeploymentMonitor[];
}

/** GET/PUT /api/namespaces/{ns}/applications/{name}/observability */
export interface ApplicationObservability {
  prometheus: ApplicationPrometheus;
  opentelemetry: ApplicationOpenTelemetry;
}

export interface ApplicationObservabilityUpdate {
  opentelemetry?: OtelInjectionSettings;
}

// --- GitOps Settings types ---

export type OciRegistryType = "ecr" | "dockerhub" | "ghcr" | "gar" | "harbor" | "generic" | "deckwatch";

export interface GitRepository {
  name: string;
  url: string;
  default_branch: string;
}

export interface OciRegistry {
  name: string;
  url: string;
  registry_type: OciRegistryType;
  builtin?: boolean;
}

export interface GitTokenSecret {
  name: string;
  secret_name: string;
  namespace: string;
  /** "configured" when a token is stored (the value is never returned). */
  encrypted_token?: string | null;
  /** GitHub endpoint origins the stored token is bound to (server-managed). */
  binding?: EndpointBinding | null;
}

export interface GitTokenSecretRequest {
  name: string;
  secret_name: string;
  token: string;
}

export interface GitTokenSecretResponse {
  name: string;
  secret_name: string;
  namespace: string;
}

export interface BranchListResponse {
  branches: string[];
  default_branch: string | null;
}

// --- Events ---

export interface EventSummary {
  namespace: string;
  name: string;
  event_type: string;
  reason: string | null;
  message: string | null;
  involved_object_kind: string;
  involved_object_name: string;
  involved_object_namespace: string | null;
  count: number | null;
  first_timestamp: string | null;
  last_timestamp: string | null;
  source_component: string | null;
  source_host: string | null;
}

export interface EventListResponse {
  events: EventSummary[];
}

// --- Secrets & ConfigMaps ---

export interface SecretSummary {
  name: string;
  namespace: string;
  secret_type: string;
  keys: string[];
  created_at: string | null;
}

export interface SecretDetail extends SecretSummary {
  data: Record<string, string>;
}

export interface SecretListResponse {
  secrets: SecretSummary[];
}

export interface CreateSecretRequest {
  name: string;
  data: Record<string, string>;
  secret_type?: string;
}

export interface ConfigMapSummary {
  name: string;
  namespace: string;
  keys: string[];
  created_at: string | null;
}

export interface ConfigMapDetail extends ConfigMapSummary {
  data: Record<string, string>;
}

export interface ConfigMapListResponse {
  configmaps: ConfigMapSummary[];
}

export interface CreateConfigMapRequest {
  name: string;
  data: Record<string, string>;
}

// --- ServiceAccounts ---

export interface ServiceAccountSummary {
  name: string;
  namespace: string;
  /** Populated when the IRSA annotation `eks.amazonaws.com/role-arn` is set. */
  irsa_role_arn: string | null;
  created_at: string | null;
  labels: Record<string, string>;
}

export interface ServiceAccountDetail extends ServiceAccountSummary {
  annotations: Record<string, string>;
}

export interface ServiceAccountListResponse {
  service_accounts: ServiceAccountSummary[];
}

export interface CreateServiceAccountRequest {
  name: string;
  annotations?: Record<string, string>;
  labels?: Record<string, string>;
}

export interface PatchServiceAccountRequest {
  annotations?: Record<string, string>;
  labels?: Record<string, string>;
}

// --- Job Pods ---

export interface JobPodSummary {
  name: string;
  phase: string;
  /** The Kubernetes Job that owns this pod. */
  job_name?: string;
  /** Build architecture (e.g. "amd64", "arm64", "manifest"). */
  arch?: string;
}

export interface JobPodListResponse {
  pods: JobPodSummary[];
}

// --- HPA Autoscaling ---

export interface HpaCondition {
  type: string;
  status: string;
  reason: string | null;
  message: string | null;
}

export interface HpaResponse {
  min_replicas: number;
  max_replicas: number;
  target_cpu_utilization: number | null;
  current_cpu_utilization: number | null;
  target_memory_utilization: number | null;
  current_memory_utilization: number | null;
  current_replicas: number;
  desired_replicas: number;
  conditions: HpaCondition[];
}

export interface HpaConfigRequest {
  min_replicas: number;
  max_replicas: number;
  target_cpu_utilization?: number;
  target_memory_utilization?: number;
}

// --- Notification Events ---

export type NotificationEventType =
  | "build_completed"
  | "build_failed"
  | "deployment_created"
  | "deployment_deleted"
  | "deployment_scaled"
  | "pod_crash_loop"
  | "application_created"
  | "application_deleted"
  | "plugin_failing"
  | "plugin_recovered";

export interface DiagnosticHistoryItem {
  job_name: string;
  status: DiagStatus;
  agent: DiagAgent | null;
  source_pod: string | null;
  started_at: string | null;
  completed_at: string | null;
  created_at: string | null;
}

export interface DiagnosticHistoryResponse {
  items: DiagnosticHistoryItem[];
}

export interface TemplatesUpdateRequest {
  templates: DeploymentTemplate[];
}

// --- Plugin schema types (Feature 1: self-describing plugin config) ---

/** `key_value` has no dedicated editor yet (see TODO.md) and falls back to a
 *  text input of its JSON value, as `unknown` (a newer plugin SDK type) does. */
export type ConfigFieldType = 'string' | 'secret' | 'bool' | 'key_value' | 'select' | 'unknown';

export interface ConfigField {
  key: string;
  label: string;
  description: string;
  field_type: ConfigFieldType;
  default?: string | null;
  required: boolean;
  options: string[];
  env_source?: string | null;
}

export interface McpTuningField {
  key: string;
  label: string;
  description: string;
  placeholder: string;
  default?: string | null;
}

export interface PluginSummary {
  name: string;
  version: string;
  description: string;
  provides: string[];
  depends_on: string[];
  config_schema: ConfigField[];
  resources: PluginResource[];
  mcp_tuning_fields: McpTuningField[];
  wasm_size_bytes: number;
  /** Lowercase hex SHA-256 of the loaded WASM bytes (same format as `shasum -a 256`). */
  sha256?: string;
  /** RFC 3339 UTC timestamp of when the binary was loaded. */
  loaded_at?: string;
}

// --- Application plugin association types (Feature 2) ---

export interface ApplicationPluginEntry {
  plugin_name: string;
  created_at: string;
  /** Whether the plugin is currently loaded in deckwatch. */
  is_loaded: boolean;
}

// --- Marketplace types ---

export type MarketplaceTrustLevel = 'verified' | 'community';

export interface MarketplaceEntry {
  name: string;
  slug: string;
  description: string;
  author: string;
  homepage: string;
  trust_level: MarketplaceTrustLevel;
  tags: string[];
  latest_version: string;
  source: PluginSource;
  allowed_hosts_hint: string[];
  /** SHA-256 hex digest of the WASM binary for the latest_version.
   *  When present, deckwatch verifies the download before loading the plugin. */
  sha256?: string;
}

export interface MarketplaceCatalog {
  version: number;
  updated_at: string;
  plugins: MarketplaceEntry[];
}

// --- Plugin-declared provisioned resources ---

export interface PluginResource {
  id: string;
  label: string;
  icon: string;
  description: string;
  singleton: boolean;
  fields: ConfigField[];
  output_keys: string[];
}

export interface ProvisionedResource {
  id: string;
  application_id: string;
  plugin_name: string;
  resource_id: string;
  fields: Record<string, string>;
  state: Record<string, string>;
  created_at: string;
  updated_at: string;
  /** What the plugin reported on a provision or refresh (absent in lists). */
  plugin_events?: PluginEventReport[];
}

/** What happened to one Kubernetes object a plugin asked deckwatch to delete. */
export interface KubernetesObjectDeletion {
  api_version: string;
  kind: string;
  name: string;
  namespace: string;
  outcome: "deleted" | "not_found" | "refused" | "failed";
  /** Why it was refused or failed. */
  reason?: string;
}

/** Health of a plugin call target. */
export type PluginHealth = "healthy" | "degraded" | "failing";

/**
 * Current state of one plugin call target: a provisioned resource, a
 * plugin's apply() for an application (`resource_id` ""), or the plugin
 * itself (`namespace` and `application` ""). From /api/plugin-status.
 */
export interface PluginStatus {
  namespace: string;
  application: string;
  plugin: string;
  resource_id: string;
  health: PluginHealth;
  last_export: string;
  last_events: PluginEventReport[];
  trace_id?: string;
  first_failure_at: string | null;
  consecutive_failures: number;
  last_success_at: string | null;
  last_changed_at: string;
  updated_at: string;
}

/** Body of DELETE …/resources/{plugin}/{resource_id}. */
export interface DeprovisionResponse {
  /** What the plugin says it did and didn't clean up ("" if nothing). */
  message: string;
  plugin_events: PluginEventReport[];
  /** The objects the plugin asked deckwatch to delete, and what happened. */
  kubernetes_resource_deletions: KubernetesObjectDeletion[];
}

export interface ProvisionRequest {
  fields: Record<string, string>;
}

// --- Preview environments ---

export interface CreatePreviewRequest {
  branch: string;
  pr_number?: number;
  host_suffix?: string;
  ttl_hours?: number;
}

export interface PreviewSummary {
  name: string;
  branch: string;
  pr_number: number | null;
  host: string | null;
  replicas_ready: number;
  replicas_desired: number;
  created_at: string | null;
  expires_at: string;
}

export interface PreviewListResponse {
  previews: PreviewSummary[];
}

// --- Promote ---

export interface PromoteRequest {
  target_namespace: string;
  target_name?: string;
  change_cause?: string;
}

export interface PromoteFieldChange {
  field: string;
  from: string | null | undefined;
  to: string | null | undefined;
}

export interface PromoteResponse {
  source_namespace: string;
  source_name: string;
  target_namespace: string;
  target_name: string;
  no_op: boolean;
  changes: PromoteFieldChange[];
}

// --- Audit log (GET /api/audit) ---

// Mirrors src/audit.rs::AuditEntry. MCP rows (source "mcp") also carry the
// tool, outcome and the client's self-reported name; their `detail` is JSON
// (McpAuditDetail). API rows have free-text detail and empty MCP fields.
export interface AuditEntry {
  id: string;
  timestamp: string;
  action: string;
  resource_type: string;
  resource_name: string;
  namespace: string;
  detail: string;
  user_identity: string;
  source: "api" | "mcp" | string;
  tool: string;
  outcome: "ok" | "error" | "denied" | "cancelled" | "";
  // What the MCP client said about itself in `initialize`: a label, never
  // an identity.
  client_name: string;
}

export interface AuditPage {
  items: AuditEntry[];
  // Pass as `cursor` for the next page; null on the last page.
  next_cursor: string | null;
}

export interface AuditQuery {
  source?: "api" | "mcp";
  action?: string;
  tool?: string;
  client?: string;
  outcome?: string;
  resource_type?: string;
  namespace?: string;
  // RFC 3339: only rows at or after this time.
  since?: string;
  order?: "asc" | "desc";
  limit?: number;
  cursor?: string;
}

// The JSON `detail` of an MCP audit row (src/handlers/mcp_audit.rs::Detail).
export interface McpAuditDetail {
  tool: string;
  outcome: "ok" | "error" | "denied" | "cancelled";
  denied_rule?: string;
  // Top-level argument keys; "?" stands for keys the tool doesn't declare.
  argument_keys: string[];
  // Only the values mcp-k8s's allowlist permits (namespace, name, image, ...).
  arguments: Record<string, string | number | boolean>;
  api_version?: string;
  client?: { name?: string; version?: string; self_reported: true };
  session_id?: string;
  trace_id?: string;
  duration_ms: number;
}

// --- MCP activity page ---

/** The time windows the MCP activity page offers. */
export type McpActivityWindow = "1h" | "24h" | "7d";
