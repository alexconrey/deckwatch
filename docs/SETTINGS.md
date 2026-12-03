# Deckwatch Settings

Runtime configuration for deckwatch is stored in the database (SQLite by
default, PostgreSQL or MySQL via `DATABASE_URL`). The Settings page in the UI
provides a sidebar tree navigation with categorized sections, letting operators
edit settings without needing to `helm upgrade` for every change.

## Storage model

- **Backend:** SeaORM `settings` table (key/value pairs with `updated_at`
  timestamps). See `src/entities/settings.rs`.
- **Migration from ConfigMap:** Older installations stored settings in a
  `deckwatch-config` ConfigMap. On upgrade, existing ConfigMap settings are
  automatically migrated to the database on first access. The chart still
  renders the ConfigMap from `settings.defaults` on every install and
  upgrade, and it is still the source of a few settings: authentication
  (`auth`, read once at startup; see [Configuring auth](#configuring-auth)),
  trace queries (`tracing`) and the GitOps branch picker's token list
  (`git_token_secrets`). Everything else comes from the database.

## Settings page sections

The Settings page renders a sidebar tree with the following sections:

| Section | Sidebar ID | What it controls |
|---------|------------|-----------------|
| **General** | `general` | Allowed namespaces, default resource limits |
| **Authentication** | `auth` | Entra ID tenant/client config and toggle for the web UI's sign-in; the API ignores them (see [Configuring auth](#configuring-auth)) |
| **AI Providers** | `ai_providers` | Server-side toggles for AI provider integrations (not browser-local) |
| **Observability** | `observability` | Prometheus runtime toggle (`prometheus_enabled`), the OTLP endpoints for deckwatch's own telemetry (`observability`), metrics config |
| **Templates** | `templates` | Deployment templates (CRUD, per-category defaults) |
| **Git Repositories** | `git_repositories` | Managed list of Git repos for GitOps dropdowns |
| **Container Registries** | `container_registries` | Managed list of OCI registries for GitOps dropdowns |
| **Plugins** | `plugins` | External WASM plugins loaded from Git repositories |
| **MCP Tuning** | `mcp_tuning` | Guardrails of the MCP endpoint's Kubernetes tools (`mcp_tuning.guardrails`), and resource-scoped org guidance injected into MCP tool descriptions |
| **Audit Log** | `audit` | Read-only view of the `audit_log` table: UI/API changes, and MCP tool calls that write, delete or exec or were denied (see [MCP.md](MCP.md#audit-log)). Retention is deployment config (`DECKWATCH_AUDIT_RETENTION_DAYS`, `DECKWATCH_AUDIT_MAX_ROWS`), not a setting |

## Schema

```jsonc
{
  "allowed_namespaces": ["default", "team-a"],
  "default_resource_limits": {
    "cpu_request": "100m",
    "memory_request": "128Mi",
    "cpu_limit": "500m",
    "memory_limit": "512Mi"
  },
  "auth": {
    "enabled": false,
    "tenant_id": "00000000-0000-0000-0000-000000000000",
    "client_id": "00000000-0000-0000-0000-000000000000",
    "redirect_uri": null,
    "scopes": "openid profile email"
  },
  "notifications": {
    "enabled": false,
    "webhook_url": ""
  },
  "prometheus_enabled": true,
  "observability": {
    "otlp_endpoint": "http://otel-collector.observability:4318",
    "otlp_metrics_endpoint": "http://prometheus.monitoring:9090/api/v1/otlp/v1/metrics"
  },
  "git_repositories": [],
  "oci_registries": [],
  "git_token_secrets": []
}
```

Fields marked optional in the Rust struct (`Option<T>`) are omitted from the
JSON payload when unset.

## API surface

| Method | Path                         | Purpose                                                                  |
|--------|------------------------------|--------------------------------------------------------------------------|
| `GET`  | `/api/settings`              | Returns the parsed settings from the database. Returns defaults if empty |
| `PUT`  | `/api/settings`              | Writes the full settings body to the database                            |
| `POST` | `/api/settings/credentials`  | Encrypts and stores AI provider keys, bound to the current endpoints     |
| `GET`  | `/api/settings/outbound`     | Endpoint defaults, credential bindings, extra CA and endpoint policy     |
| `GET`  | `/api/settings/observability` | Where each signal of deckwatch's own telemetry goes, now and after a restart |

## Endpoints and outbound TLS

The AI provider and GitHub endpoints (Anthropic API, Vertex AI token URL and
API host, Bedrock, GitHub API / web / raw, for GitHub Enterprise) are
settings under `endpoints`, with the public endpoints as defaults. Values are
validated (`https://` only, no userinfo), every change is audit-logged, and a
stored credential is only sent to the host it was saved for: after changing
an endpoint, re-enter the credential. Extra trusted CAs come from
`DECKWATCH_EXTRA_CA_FILE` (Helm: `outbound.extraCaBundle`). See
[TLS.md](TLS.md) for the full rules, the trust behaviour and what changes
with the move to rustls.

## Key behaviors

### Prometheus toggle

Prometheus metrics collection is a runtime toggle controlled by the
`prometheus_enabled` field in settings (default: `true`). Toggling this in the
Observability section enables or disables the `/metrics` scrape endpoint
without requiring a pod restart.

### deckwatch's own telemetry

`observability.otlp_endpoint` (OTLP/HTTP base URL of a collector, for traces
and logs) and `observability.otlp_metrics_endpoint` (full URL of Prometheus's
OTLP receiver, for metrics) tell deckwatch where to export its own telemetry.
Both are optional and validated on save (`http://` or `https://`, no
credentials, query or fragment), and every change is audit-logged. deckwatch
reads them at startup, so a change applies after a restart, and an
`OTEL_EXPORTER_OTLP_*ENDPOINT` environment variable wins, per signal. A `PUT`
that omits `observability` (or `tracing`) keeps the stored value. See
[TRACING.md](TRACING.md#10-deckwatchs-own-telemetry). Applications with
OpenTelemetry injection on get these endpoints too (never the environment
variables), within seconds of a change, which restarts their pods once; see
[TRACING.md](TRACING.md#5-exporting-from-your-workloads).

### Grafana link

`observability.grafana_url` (the base URL of the Grafana with deckwatch's
dashboards, such as `https://grafana.example.com`) and
`observability.grafana_mcp_dashboard_uid` (empty means `deckwatch-mcp`, the
uid of the bundled MCP dashboard) give the MCP activity page its **Open in
Grafana** link, `<grafana_url>/d/<uid>` over the page's time window. The URL is
checked like the OTLP endpoints (`http://` or `https://`, no credentials,
query or fragment), and the uid like Grafana checks one (up to 40 letters,
digits, `-` and `_`). They apply as soon as they are saved, and every change
is audit-logged. See [MCP.md](MCP.md#metrics-in-grafana) for importing the
dashboards.

### Container registry

The embedded OCI registry is controlled by the Helm chart
(`registry.enabled` in `values.yaml`), not by the settings page. The Helm
chart passes `DECKWATCH_REGISTRY_ENABLED` and `DECKWATCH_REGISTRY_PUBLIC_URL`
environment variables to the pod, which populate `AppState.registry_enabled`
and `AppState.registry_public_url`. The settings page displays registry
status but cannot toggle it.

### AI provider toggles

AI provider configuration (which providers are active, API keys, rate limits)
is managed server-side in the database via the AI Providers settings section.
These are not browser-local preferences -- they are shared across all users
and take effect immediately.

## Configuring auth

Authentication is off by default, and the only switch the API obeys is the
Helm value `settings.defaults.auth`. The chart renders it into the settings
ConfigMap, and deckwatch reads it from there once, at startup. See
[AUTH.md](AUTH.md) for the Entra app registration and the steps.

The Authentication section of the Settings page doesn't protect the API
([#360](https://github.com/alexconrey/deckwatch/issues/360)). It saves its
values to the database, where only the web UI reads them, after a page
reload, to decide whether to send users to Entra to sign in. Keep them the
same as the Helm values:

- With the Helm value on and the switch off, the web UI doesn't sign users
  in, and its API calls fail with `401`.
- With the switch on and the Helm value off, users sign in, but the API
  still answers requests without a token.

Turn the switch on before the Helm value: once the API requires a token,
saving settings needs one too.

The MCP endpoint (`/mcp`) never requires a token, whatever these settings
say ([#361](https://github.com/alexconrey/deckwatch/issues/361)). Fixing
both waits on the decisions in
[#359](https://github.com/alexconrey/deckwatch/issues/359).

## Configuring notifications

Notifications go to one webhook: Slack, Microsoft Teams, or any receiver of
JSON (the payload carries `text`, `event_type` and the structured `event`).
Set them under Settings → Notifications:

- `enabled` and `webhook_url`;
- `event_types`: the event types to send (empty sends all);
- `namespaces`: the namespaces to send about (empty sends all).

Settings are read from the database on every send, so a change applies to
the next notification. The **Test** button sends a test message. If the
webhook answers with an error, the button shows only its status code; the
start of the response body is in deckwatch's log (`webhook returned an error
status`), with credentials in URLs masked.

What deckwatch sends today:

| Event type | When |
|---|---|
| `plugin_failing` | A plugin target starts failing: a provisioned resource, a plugin's `apply()` for an application, or a plugin that fails to load. Sent once when it starts failing, never on every reconcile. |
| `plugin_recovered` | A failing plugin target works again. |

A target that fails again within 10 minutes of its last `plugin_failing`
notification sends nothing (nor its next recovery), so a flapping plugin
can't flood the channel. A plugin that fails to load concerns every
namespace and ignores the `namespaces` filter. Plugin text in the message is
escaped, so it can't become a Slack mention or link. The other event types
(`build_*`, `deployment_*`, `application_*`, `pod_crash_loop`) can be
selected but aren't sent yet.

## Local development

When running the backend locally (e.g. `cargo run`), the database defaults to
a SQLite file. No ConfigMap setup is required. Settings are persisted
automatically on first `PUT` via the Settings page.

For legacy ConfigMap compatibility during local dev:

```bash
kubectl create namespace deckwatch
kubectl create configmap deckwatch-config -n deckwatch \
  --from-literal=settings='{"allowed_namespaces":[]}'
```


## Plugin `inherit_env_keys`

Plugins read their config via `extism_pdk::config::get()`. For values that
are already set as pod environment variables, you can avoid storing them in
settings by listing their names in `inherit_env_keys`. Deckwatch reads those
keys from the deckwatch process environment at each plugin invocation and
injects them — overriding any same-named entry in the static `config` map so
live/rotated values always win. `inherit_env_file_keys` does the same with the
contents of a file whose path is in an environment variable, such as a
workload identity token:

```jsonc
{
  "plugins": [{
    "name": "aws",
    "inherit_env_keys": ["AWS_REGION", "AWS_ROLE_ARN"],
    "inherit_env_file_keys": { "AWS_IDENTITY_TOKEN": "AWS_WEB_IDENTITY_TOKEN_FILE" }
  }]
}
```

Deckwatch never passes its own secrets, by either list:
`DECKWATCH_ENCRYPTION_KEY`, `DECKWATCH_DATABASE_URL`, static AWS credentials
(`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`, which the
registry's S3 storage uses) and the OTLP exporter's headers
(`OTEL_EXPORTER_OTLP_HEADERS` and the per-signal `OTEL_EXPORTER_OTLP_*_HEADERS`).
The plugin call reports a `plugin.policy_rejected` warning instead. Give a
plugin its own credentials in its `config`, or a workload identity token.

## MCP Tuning

### Kubernetes tool guardrails

`mcp_tuning.guardrails` holds the switches of the Kubernetes tools agents call
through the MCP endpoint. The defaults are secure, but keep `apply_manifest`:

```jsonc
{
  "mcp_tuning": {
    "guardrails": {
      "workload_policy": "restrictive",      // or "permissive": every workload guardrail off
      "exceptions": [],                      // rules restrictive lets through, e.g. "allow_load_balancer"
      "allowed_custom_resource_groups": [],  // e.g. "cert-manager.io", or "*"; none refuses custom resource writes
      "allow_privileged_csr": false,         // approve_csr for system:masters and other system: identities
      "apply_manifest_enabled": true,        // raw manifests; bypasses the workload guardrails
      "secret_decode_enabled": false,        // get_secret can return values
      "secure_defaults": true                // runAsNonRoot and friends in the typed create tools
    }
  }
}
```

`GET /api/settings` always returns the block; a `PUT` that omits it keeps the
stored one, and an invalid value (an unknown exception, a name that isn't an
API group, a built-in group such as `apps`) is refused with 400. Every change
is audit-logged as `mcp_tuning.guardrails.<field>`, and applies from the next
MCP request. What each setting does, and what they don't cover:
[MCP.md](MCP.md#guardrails).

### Guidance

Org-specific guidance injected into MCP tool descriptions at `tools/list` time.
Each hint is appended only to tools in its resource group — namespace guidance
only appears when Claude is working with namespaces, deployment guidance only
when working with deployments. Keeps instructions contextual without flooding
every interaction.

| Field | Tools affected |
|---|---|
| `global` | All tools (via `initialize` response `instructions` field) |
| `namespaces` | `create_namespace`, `list_namespaces`, `create_application`, etc. |
| `deployments` | `create_deployment`, `update_deployment`, `scale_deployment`, etc. |
| `applications` | `create_application`, `list_applications`, `scale_application`, `list_templates`, etc. |
| `gitops` | `set_gitops`, `trigger_build`, `list_builds`, `get_build_log`, etc. |
| `ingresses` | `create_ingress`, `update_ingress`, `list_ingresses`, etc. |
| `pods` | `list_pods`, `get_pod_logs`, `exec_pod`, `evict_pod`, etc. |
| `secrets` | `list_secrets`, `get_secret`, `create_secret`, etc. |
| `nodes` | `list_nodes`, `cordon_node`, `uncordon_node`, `drain_node` |
| `storage` | `list_pvcs`, `create_pvc`, `list_storageclasses`, etc. |
| `plugins` | `list_plugins`, `enable_plugin`, `validate_plugin`, `associate_plugin`, `provision_resource`, etc. |

Example — enforcing team-based namespaces:

```jsonc
{
  "mcp_tuning": {
    "namespaces": "This org uses team-based namespaces (team-platform, team-rad, team-avionics). When creating applications, always ask which team owns this work and use their existing namespace. Never create per-application namespaces.",
    "deployments": "All deployments must have resource requests and limits set. Readiness probes are required for production workloads."
  }
}
```
