# Deckwatch Plugin System

Deckwatch supports external plugins — compiled WASM binaries hosted in Git repositories — that can inject environment variables and sidecar containers into Kubernetes Deployments at create/update time. Plugins live entirely outside the deckwatch codebase, letting organizations add org-specific behaviour without forking deckwatch.

---

## Overview

### What plugins can do

| Capability | Use case |
|---|---|
| **Env var injection** | Wire external services into deployments: database URLs, secret manager addresses, feature flag endpoints, service discovery config |
| **Sidecar injection** | Add org-managed containers to pods: service mesh agents, log shippers, monitoring collectors, security scanners |

### What plugins cannot do

- Plugins cannot deny or block deployments (they can only add; they cannot remove or replace user-supplied values)
- Plugins have no filesystem access and no network access of their own: they run without WASI. They can make HTTP requests only through extism's HTTP host function, and only to the hosts in their `allowed_hosts` setting (none when it's empty). The one host function deckwatch adds is `now`, the current Unix time. See [WASM sandboxing](#wasm-sandboxing). Many plugins need no network at all: they receive context and return Kubernetes manifests, and operators like ACK and ESO make the cloud API calls after those manifests land in the cluster.
- Plugins cannot read Kubernetes secrets or cluster state — all context is passed by deckwatch in the `PluginContext` struct

### Injection rules

1. **User values always win.** If an env var name already exists on the primary container, the plugin's value is silently skipped.
2. **Sidecars don't duplicate.** If a container with the plugin's sidecar name already exists in the pod, the sidecar is skipped.
3. **Opt-in by annotation.** Plugins act on deployments that carry a specific annotation. A deployment with no relevant annotation gets no injection.

### Roadmap

| Capability | Status | Notes |
|---|---|---|
| Env var injection | Shipped | Static values, `secretKeyRef`, `configMapKeyRef` |
| Sidecar injection | Shipped | |
| Kubernetes resource creation | Shipped | CRDs, ExternalSecrets, CronJobs, etc. via server-side apply |
| Kubernetes object deletion on deprovision | Shipped (SDK v0.10.0) | `deprovision()` returns `delete_kubernetes_resources`; deckwatch deletes ServiceAccounts and Jobs in the application's namespace. See [Deleting Kubernetes objects on deprovision](#deleting-kubernetes-objects-on-deprovision) |
| ServiceAccount binding | Shipped (SDK v0.3.0) | Plugin declares `service_account_name`; deckwatch sets it on the pod template |
| ServiceAccounts created by deckwatch | Shipped (SDK v0.10.2 for `provision()`) | Plugins ask with `wants_service_account` (`apply()`) or `wants_service_accounts` (`provision()`); deckwatch creates or patches them, but never the namespace's `default`. See [Creating ServiceAccounts](#creating-serviceaccounts) |
| Plugin dependency resolution | Shipped (SDK v0.4.0) | `metadata()` export, `provides`/`depends_on`, topological sort, output threading |
| Plugin networking (`allowed_hosts`) | Shipped | Controls which URLs the plugin can reach via extism HTTP host function |
| Plugin config injection (`config` + `inherit_env_keys`) | Shipped | Static config map + live env var passthrough for rotated credentials |
| MCP resource-scoped hints | Shipped | Per-group org guidance injected into tool descriptions at `tools/list` time |
| Agent Skills | Shipped (SDK v0.10.2) | `metadata()` returns `skills`; deckwatch serves them to AI agents over MCP while the plugin is enabled. See [Agent Skills](#agent-skills) |
| ServiceAccount management UI | Planned | Create/manage ServiceAccounts from the deckwatch UI, not just via plugins |
| deckwatch UI for plugin management | Shipped | Settings → Plugins |

---

## Lifecycle

```
deckwatch startup
  └─ load settings from DB
      └─ for each enabled plugin:
           fetch .wasm from configured source (GitHub raw / GitHub Release / HTTPS URL)
           cache wasm bytes in AppState.plugins

deckwatch settings PUT
  └─ save new settings to DB
      └─ background task: re-fetch plugins from new config
           update AppState.plugins (atomic swap via RwLock)

deployment create or update (see "Which writes run plugins" below)
  └─ build the Deployment from the request (mcp-k8s builds it, behind its
     guardrails, for MCP create_deployment and update_deployment)
      └─ for each loaded plugin:
           instantiate plugin (fresh WASM instance per call)
           call plugin.apply(PluginContext{namespace, name, annotations, labels})
           merge returned env_vars into primary container (skipping existing names)
           merge returned sidecars into pod spec (skipping existing container names)
           record injected names in deployment annotations
      └─ write the merged Deployment to the Kubernetes API, once
```

Every call compiles the plugin's WebAssembly before instantiating it. With
`DECKWATCH_CACHE_DIR` set, as the Helm chart does by default (its `cache`
values), compiled code is cached on disk in that directory: each pod compiles
a plugin binary once, and later calls load it from the cache. Without it,
every call compiles. A cache directory deckwatch can't use is logged and the
cache turned off; the cache never makes a plugin call fail.

### Which writes run plugins

Plugins run when deckwatch itself creates or updates a whole Deployment,
before it is written, so their changes go out in the same write (and the same
rollout):

| Write | Web UI and REST API | MCP |
|---|---|---|
| Create a Deployment | `POST /api/namespaces/{ns}/deployments` | `create_deployment` |
| Update a Deployment | `PUT /api/namespaces/{ns}/deployments/{name}` | `update_deployment` |
| A new application's starter Deployment | `POST /api/namespaces/{ns}/applications` with `create_deployment` or `git` | `create_application` (`create_deployment` defaults to true) |

Every one of them runs the same plugin step, on the Deployment as the write
leaves it. The plugins see its annotations, including the ones the same
request sets (`annotations` on the REST create and update, or on MCP
`create_deployment` and `update_deployment`), so a Deployment opted in to a
plugin gets the plugin's changes in that write (see
[Opt-in annotations](#opt-in-annotations)). They
also see its pod template's labels. Their results are
handled the same way: the same env vars, sidecars, init containers, volumes and
ServiceAccount in the Deployment, the same annotations recording them, the same
Kubernetes objects and ServiceAccounts applied once the Deployment is written,
and the same plugin status, Kubernetes Events and events in the response
(`plugin_events` from the REST API; after the result, inside the
untrusted-content fence, over MCP).

**Over MCP**, `create_deployment` and `update_deployment` are mcp-k8s's
typed tools. mcp-k8s still builds the Deployment (for an update, its patch,
checked with a server-side dry run) and checks it against the
[guardrails](MCP.md#guardrails) before any plugin runs: a call they refuse
runs no plugin. Deckwatch then runs the plugins on the result, checks what they
added against the guardrails too, and writes once, itself. With no plugin
loaded, the tools are mcp-k8s's, unchanged. (`create_application` is one of
deckwatch's own tools, which the guardrails don't check.) Some details:

- `create_deployment` takes the opt-in annotations (`annotations`, the
  Deployment's, which plugins read) and labels (`labels`). `update_deployment`
  takes `annotations` too (mcp-k8s 0.8.1), merged into the Deployment's, and
  `pod_annotations`, the pod template's; either can be the only field. The
  annotations are in mcp-k8s's patch and in the dry run's result the plugins
  run on, so they act on the new annotations, and a `null` that removes one
  stays in the patch deckwatch writes. As through the REST API, deckwatch
  refuses changes to its own [bookkeeping annotations](#annotation-tracking)
  in both tools, before mcp-k8s runs.
- A Deployment created over MCP gets mcp-k8s's secure defaults before the
  plugins run. One of them leaves out the ServiceAccount token
  (`automountServiceAccountToken: false`) when the call names no service
  account; when a plugin binds the pods to one, deckwatch mounts its token, as
  the REST API does, unless the call set `automount_service_account_token`.
- A `service_account`-only `update_deployment` is deckwatch's own patch, which
  the guardrails don't check, with or without plugins; the plugins run on it
  too.
- An update the plugins take part in is retried from the start, plugins
  included, when the Deployment changes between mcp-k8s's dry run and the write.

**Still without plugins**, until deckwatch runs them from a mutating admission
webhook (the second step of
[#283](https://github.com/alexconrey/deckwatch/issues/283)): the YAML editor,
kubectl, GitOps tools and deckwatch's own image updates after a build, MCP
`apply_manifest`, cloning and promoting a Deployment, and the actions that
change one thing (scale, restart, rollback, probes and containers in the UI or
the REST API, and over MCP `scale_application`, `restart_application`,
`scale_deployment`, `restart_deployment`, `rollback_deployment`,
`update_deployment_labels`, `update_deployment_annotations` (the pod
template's annotations) and `update_deployment_affinity`). A Deployment
changed only these ways gets its plugins' changes the next time one of the
writes above saves it. Separately, the reconcile loop applies an application's
provisioned resources to its workloads every 10 seconds.

### Time limit

Every plugin call (`metadata()`, `apply()`, `provision()` or `deprovision()`)
may run for at most `DECKWATCH_PLUGIN_CALL_TIMEOUT` seconds, 60 by default.
extism stops a call that runs longer, and the call fails with
`plugin.timeout`, reported like any other plugin failure (see
[Events, warnings and errors](#events-warnings-and-errors)). The plugin's HTTP
requests count toward the limit: extism gives each request what's left of it
as the request's timeout, so a server that accepts the connection and never
answers can't hold up a call past the limit. Compiling the plugin before the
call doesn't count.

Calls normally take well under a second, so the default leaves room for a
`provision()` that makes several API calls. To change it, set
`DECKWATCH_PLUGIN_CALL_TIMEOUT` to a whole number of seconds from 1 to 3600,
with the Helm chart's `extraEnv`:

```yaml
extraEnv:
  - name: DECKWATCH_PLUGIN_CALL_TIMEOUT
    value: "120"
```

Plugin calls always have a time limit: deckwatch doesn't start with `0`, an
empty value or anything else outside that range, and says why. The
`starting deckwatch` log line shows the limit in use
(`plugin_call_timeout_secs`).

---

## Configuring plugins

Plugins are configured as part of `DeckwatchSettings`, stored in the deckwatch database and editable via Settings → Plugins in the UI or via `PUT /api/settings`.

### Schema

```jsonc
{
  "plugins": [
    {
      // Required. Unique name, used as annotation key suffix.
      // Must be lowercase alphanumeric + hyphens.
      "name": "org-vault-provider",

      // Optional. Defaults to true. Set false to disable without removing config.
      "enabled": true,

      // Required. Where to fetch the .wasm binary.
      "source": {
        // "github" or "url"
        "type": "github",

        // For type "github":
        "repo": "myorg/deckwatch-plugin-vault",  // "owner/repo"
        "ref": "v1.2.0",                          // tag, branch, or full SHA
        "path": "plugin.wasm",                    // path to .wasm in repo or release
        "use_release": true                        // true = GitHub Release asset
                                                   // false = raw file in repo
      },

      // Optional. Name of a git_token_secrets entry for private repos.
      "token_secret": "my-github-pat",

      // Optional. Hosts the plugin can reach via extism's HTTP host function.
      // Supports glob patterns. Empty = deny all outbound HTTP from the plugin.
      "allowed_hosts": ["*.amazonaws.com"],

      // Optional. Key-value config injected into the plugin's extism namespace.
      // The plugin reads these via extism_pdk::config::get("KEY").
      // Use for static credentials, endpoints, or plugin-specific settings.
      "config": { "AWS_REGION": "us-east-1" },

      // Optional. Environment variable names to read from the deckwatch process
      // environment and inject into the plugin config at invocation time.
      // These OVERRIDE same-named "config" entries so live/rotated values
      // always win. deckwatch's own secrets are never passed (see
      // SETTINGS.md, "Plugin inherit_env_keys").
      "inherit_env_keys": ["AWS_ROLE_ARN"],

      // Optional. Config key -> environment variable holding a file path;
      // the plugin receives the file's contents (e.g. a workload identity token).
      "inherit_env_file_keys": { "AWS_IDENTITY_TOKEN": "AWS_WEB_IDENTITY_TOKEN_FILE" }
    }
  ]
}
```

### Config field types

A plugin declares its settings in `metadata().config_schema`, and the plugin
settings page renders one control per field. Every value is stored as a string.

| `field_type` | Control | Stored value |
|---|---|---|
| `string` | Text input | As entered |
| `secret` | Masked input | Encrypted at rest when deckwatch has an encryption key (the Helm chart always sets one); the plugin gets the plaintext |
| `bool` | Switch | `"true"` or `"false"` |
| `key_value` | Text input of the JSON value (a row-per-pair editor is planned) | JSON object of string keys to string values, e.g. `{"Team":"platform"}`; empty means no pairs |
| `select` | Dropdown of `options` | The chosen option |
| anything else | Text input | As entered |

- **`secret` values reach the plugin decrypted**, in every call except the
  `metadata()` call that loads the plugin, which runs before deckwatch knows
  the schema. A value saved unencrypted (through MCP `update_plugin_config`,
  the chart's `settings.defaults`, or before an encryption key was set) is
  passed as it is. A value that looks encrypted but doesn't decrypt is passed
  as stored, and deckwatch logs a warning naming the plugin and field. Usually
  the encryption key has changed since the value was saved, so enter it
  again. Ciphertext has no marker, so an unencrypted value that happens to
  look like it (an AWS secret access key saved through MCP, say) is warned
  about too; saving it in the settings form stores it encrypted.
- **`key_value` values are validated on save**, both in the UI and in MCP
  `update_plugin_config`. Anything but an object of strings is rejected with a
  400 or an error, and nothing in that save is written. Over MCP you can pass the
  object itself (`{"RESOURCE_TAGS": {"Team": "platform"}}`) or its JSON string.
- **An unrecognised `field_type`**, from a plugin built against a newer SDK, is
  treated as plain text instead of failing the whole `metadata()` parse. Before
  this, one unknown type made deckwatch drop every config field and resource
  the plugin declares.

### Source types

#### `github` — GitHub repository

Fetches from `raw.githubusercontent.com` (when `use_release: false`) or from GitHub Release assets (when `use_release: true`).

```jsonc
// Raw file in repo (good for development, pinning to a branch)
{
  "type": "github",
  "repo": "myorg/my-plugin",
  "ref": "main",
  "path": "dist/plugin.wasm",
  "use_release": false
}

// GitHub Release asset (recommended for production — immutable per tag)
{
  "type": "github",
  "repo": "myorg/my-plugin",
  "ref": "v1.0.0",
  "path": "plugin.wasm",
  "use_release": true
}
```

#### `url` — Arbitrary HTTPS URL

Useful for self-hosted Gitea, Forgejo, S3, or any HTTPS-accessible binary.

```jsonc
{
  "type": "url",
  "url": "https://artifacts.myorg.internal/deckwatch-plugins/vault-provider-v1.2.0.wasm"
}
```

### Private repository authentication

For private repositories, create a `git_token_secrets` entry pointing at a Kubernetes Secret that holds a personal access token with `repo` scope (or `contents:read` for fine-grained tokens):

```jsonc
// In git_token_secrets:
{
  "name": "my-github-pat",
  "secret_name": "deckwatch-github-token",
  "namespace": "deckwatch"
}
```

The Secret must have a `token` key:

```yaml
apiVersion: v1
kind: Secret
metadata:
  name: deckwatch-github-token
  namespace: deckwatch
stringData:
  token: ghp_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx
```

Reference the entry by name in the plugin config:

```jsonc
{
  "name": "my-private-plugin",
  "enabled": true,
  "source": { "type": "github", "repo": "myorg/private-plugin", "ref": "v1.0.0", "path": "plugin.wasm", "use_release": true },
  "token_secret": "my-github-pat"
}
```

---

## Opt-in annotations

Plugins act only on deployments that carry specific annotations: the
Deployment's own (`metadata.annotations`), which deckwatch passes to `apply()`
as `annotations`. The annotation keys are entirely defined by the plugin —
deckwatch does not prescribe them; each plugin's README names its own. Set
them in the write that should run the plugin, and it acts in that same write:

**A new Deployment:** `annotations` in the create, through the REST API
(`POST /api/namespaces/{ns}/deployments`) or MCP `create_deployment`:

```json
{
  "name": "my-app",
  "image": "registry.example.com/my-app:1.4.2",
  "annotations": { "myorg.io/vault": "enabled", "myorg.io/mesh": "enabled" }
}
```

**An existing Deployment:** `annotations` in the REST update,
`PUT /api/namespaces/{ns}/deployments/{name}`, or in MCP `update_deployment`.
They're merged into the Deployment's: a key with a value is added or
replaced, a key set to `null` is removed, and the others are kept. The update
needs no other field, and the fields it leaves out are kept:

```bash
curl -X PUT https://deckwatch.example.com/api/namespaces/my-namespace/deployments/my-app \
  -H 'Content-Type: application/json' \
  -d '{"annotations": {"myorg.io/vault": "enabled", "myorg.io/mesh": null}}'
```

Over MCP, `update_deployment` with
`"annotations": {"myorg.io/vault": "enabled", "myorg.io/mesh": null}` does the
same.

**Not these:** anything named `pod_annotations` (in the REST update, and in
MCP `create_deployment` and `update_deployment`) and the MCP tool
`update_deployment_annotations`, which merges the keys it's given into them,
set the pod template's annotations (`spec.template.metadata.annotations`).
Plugins don't read those.

The annotations deckwatch writes itself can't be set this way (see
[Annotation tracking](#annotation-tracking)).

The YAML editor, kubectl and GitOps can add the annotations too, but don't run
the plugins: they run the next time deckwatch creates or updates the
Deployment (see [Which writes run plugins](#which-writes-run-plugins)):

```yaml
metadata:
  annotations:
    myorg.io/vault: "enabled"
```

```bash
kubectl annotate deployment my-app myorg.io/vault=enabled -n my-namespace
```

---

## Annotation tracking

Deckwatch records what each plugin injected using deployment-level annotations. These are written automatically and should not be edited manually.

| Annotation key | Value | Purpose |
|---|---|---|
| `deckwatch.plugin-env/<plugin-name>` | `VAR_ONE,VAR_TWO` | Comma-separated env var names injected by this plugin |
| `deckwatch.plugin-sidecar/<plugin-name>` | `mesh-agent,log-shipper` | Comma-separated sidecar names injected by this plugin |
| `deckwatch.plugin-sa/<plugin-name>` | `my-app-vault` | The ServiceAccount deckwatch bound the pods to for this plugin |

These annotations are how deckwatch knows what to clean up if a plugin is disabled and the deployment is next updated.

Changing them through `annotations` is refused, naming the keys: by the REST
create and update (with 400) and by MCP `create_deployment` and
`update_deployment`. So is changing
the annotations deckwatch's reconcilers keep on the workloads they patch:
`plugins.deckwatch.io/fields-owner`
([provisioned resources](DEPLOYMENTS.md#sidecar-containers-plugins)) and
`observability.deckwatch.io/otel-env`
([OpenTelemetry injection](TRACING.md#5-exporting-from-your-workloads)). An
update may send one back with the value it already has. Plugins' own keys are
never refused, even under `deckwatch.io/` or `<plugin>.deckwatch.io/`. The
YAML editor and kubectl can still change them all.

---

## Creating ServiceAccounts

ServiceAccounts are managed by deckwatch, not by plugins. A plugin that needs one (for example to bind an IAM role through IRSA) asks for it, and deckwatch creates it, or patches the IRSA annotation onto an existing one:

- **`apply()`** returns `wants_service_account` (one): the ServiceAccount the Deployment's pods run as. deckwatch also binds the pods to it, unless the Deployment already uses another non-default ServiceAccount, which it never replaces (it reports a `plugin.policy_rejected` warning instead).
- **`provision()`** returns `wants_service_accounts` (SDK v0.10.2), one per pod identity the resource needs, such as the application's IRSA account and a bootstrap Job's. Each pod still runs as one ServiceAccount. No pod is bound to them here: the application's pods get theirs from `apply()`, and a Job names its own.

```json
{
  "state": { "DB_HOST": "…" },
  "wants_service_accounts": [
    { "name": "shop-aws-sa", "irsa_role_arn": "arn:aws:iam::<account>:role/shop" },
    { "name": "shop-db-bootstrap", "irsa_role_arn": "arn:aws:iam::<account>:role/shop-bootstrap" }
  ]
}
```

How deckwatch handles them:

- Only in the application's namespace (the Deployment's namespace for `apply()`). A request has no namespace field.
- New ServiceAccounts are labelled `app.kubernetes.io/managed-by: deckwatch`. An existing one keeps its labels and only gets `eks.amazonaws.com/role-arn` set, when `irsa_role_arn` isn't empty.
- They're created **before** the result's `kubernetes_resources` are applied, so those objects (a Job) can run as one. That holds on provision, refresh, the background re-poll, and Deployment create and update.
- A failure doesn't fail the request. It's reported as a `plugin.k8s_apply_failed` error event against the plugin, naming the ServiceAccount, on the plugin's status and in the provision or refresh response.
- Never the namespace's `default` ServiceAccount. Every pod that doesn't name a ServiceAccount runs as `default`, so an IAM role on it would reach all of them. deckwatch refuses a request for `default`, with or without `irsa_role_arn`, and reports a `plugin.policy_rejected` error event against the plugin instead. The plugin's other ServiceAccounts and objects are still handled.

Prefer these requests to a raw `ServiceAccount` in `kubernetes_resources`, which deckwatch server-side applies as the plugin wrote it. The one exception is a raw `default` ServiceAccount: deckwatch refuses it in any namespace, with the same `plugin.policy_rejected` event.

## Deleting Kubernetes objects on deprovision

A plugin can't delete Kubernetes objects itself. When a provisioned resource is removed, deckwatch calls the plugin's `deprovision()` export, and the plugin can list objects for deckwatch to delete in `delete_kubernetes_resources` (SDK v0.10.0):

```json
{
  "errors": [],
  "message": "Deleted IAM role team-shop-rds",
  "delete_kubernetes_resources": [
    { "api_version": "batch/v1", "kind": "Job", "name": "shop-db-bootstrap-1a2b3c4d" },
    { "api_version": "v1", "kind": "ServiceAccount", "name": "shop-db-bootstrap" }
  ]
}
```

Deckwatch deletes them after `deprovision()` returns, whether the resource was removed through the API or the MCP `deprovision_resource` tool:

- Only in the application's namespace. An entry has no namespace field; a `namespace` key is ignored.
- Only `v1` `ServiceAccount` and `batch/v1` `Job`. Other kinds, and invalid object names, are refused.
- Jobs first, with background propagation so their pods are deleted too; then ServiceAccounts.
- A ServiceAccount that a Deployment, CronJob or Job in the namespace still uses is kept, because deleting it would stop new pods from being created. The namespace's `default` ServiceAccount is never deleted.
- An object that's already gone counts as deleted.
- Every object gets an audit entry (action `delete`, outcome in the detail). Refusals and failures are also logged as warnings and counted in `deckwatch_plugin_errors_total` (`k8s_delete_refused`, `k8s_delete_failed`). None of them stops the resource record from being removed.

The `DELETE …/resources/{plugin}/{resource_id}` response and the MCP tool's response report each object's outcome in `kubernetes_resource_deletions`, next to the plugin's `message` and events.

---

## Writing a plugin

See [deckwatch-plugin-sdk](https://github.com/alexconrey/deckwatch-plugin-sdk) for the SDK crate and full development guide.

deckwatch reads plugin output with the SDK's own types, at the version pinned in its `Cargo.toml`. Fields from a newer SDK that deckwatch's version doesn't have are ignored.

### Minimal plugin

```rust
use deckwatch_plugin_sdk::{EnvVarSpec, PluginContext, PluginMetadata, PluginResult};
use extism_pdk::*;

#[plugin_fn]
pub fn metadata() -> FnResult<Json<PluginMetadata>> {
    Ok(Json(PluginMetadata {
        name: "vault".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        description: "Injects VAULT_ADDR into opted-in deployments".into(),
        ..Default::default()
    }))
}

#[plugin_fn]
pub fn apply(Json(ctx): Json<PluginContext>) -> FnResult<Json<PluginResult>> {
    let mut result = PluginResult::default();

    if ctx.annotations.get("myorg.io/vault").map(String::as_str) == Some("enabled") {
        result
            .env_vars
            .push(EnvVarSpec::value("VAULT_ADDR", "https://vault.example.com:8200"));
    }

    Ok(Json(result))
}
```

`EnvVarSpec::secret_key_ref` and `EnvVarSpec::config_map_key_ref` build a
variable that reads a Secret or ConfigMap key instead.

### Required Cargo.toml settings

```toml
[lib]
crate-type = ["cdylib"]   # produces a WASM module

[dependencies]
extism-pdk = "1"
deckwatch-plugin-sdk = { git = "https://github.com/alexconrey/deckwatch-plugin-sdk", tag = "v0.10.2" }
```

Pin the SDK with a `tag`. Keep `crate-type = ["cdylib"]` on its own: with
`"rlib"` added, `cargo test` on the host fails to link, unless every
`#[plugin_fn]` is also marked `#[cfg(target_arch = "wasm32")]`. Unit-test the
logic in plain functions instead (the SDK's README shows how).

### Required `.cargo/config.toml`

```toml
[build]
target = "wasm32-unknown-unknown"
```

### Build

```bash
rustup target add wasm32-unknown-unknown
cargo build --release --target wasm32-unknown-unknown
```

### Example repo

[alexconrey/deckwatch-plugin-example](https://github.com/alexconrey/deckwatch-plugin-example) is a reference implementation with both env var and sidecar injection, unit tests, and a GitHub Actions release workflow.

---

## Agent Skills

A plugin can contribute [Agent Skills](https://agentskills.io/specification)
(SDK v0.10.2): step-by-step instructions an AI agent loads when a task calls
for them, such as the plugin's provisioning workflow. Deckwatch serves them
over MCP, next to its own skills, only while the plugin is enabled and loaded
(see [Skills in MCP.md](MCP.md#skills)), so installations without the plugin
never see them.

### Writing a skill

Give each skill its own directory in the plugin crate. **The name starts
with the plugin's `metadata.name` and `-`** (`vault-opt-in` for the `vault`
plugin): that's the plugin's own name, not the name it's configured under in
deckwatch's settings, which can differ from one installation to the next.

```text
my-deckwatch-plugin/
├── Cargo.toml
├── skills/
│   └── vault-opt-in/
│       ├── SKILL.md
│       └── references/
│           └── annotations.md
└── src/
    └── lib.rs
```

`SKILL.md` starts with YAML frontmatter: `name`, equal to the directory name,
and a `description` that says what the skill does and when to use it, which
is all an agent sees before it loads the skill.

```markdown
---
name: vault-opt-in
description: Opt a Deployment in to the vault plugin, which adds VAULT_ADDR to its first container. Use when an application needs Vault's address, or a Deployment is missing VAULT_ADDR.
---

# Opt a Deployment in to Vault

Add the annotation `myorg.io/vault: "enabled"` to the Deployment's
`metadata.annotations`. Details: [references/annotations.md](references/annotations.md).
```

Return the skills from `metadata()` with `include_skill!`, which embeds the
files when the plugin is built (list every file besides `SKILL.md`), and
check them in a test with `validate_skills()`:

```rust
use deckwatch_plugin_sdk::{include_skill, PluginMetadata};
use extism_pdk::*;

#[plugin_fn]
pub fn metadata() -> FnResult<Json<PluginMetadata>> {
    Ok(Json(metadata_inner()))
}

fn metadata_inner() -> PluginMetadata {
    PluginMetadata {
        name: "vault".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        skills: vec![include_skill!(
            "skills/vault-opt-in",
            ["references/annotations.md"]
        )],
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skills_are_valid() {
        assert_eq!(metadata_inner().validate_skills(), Ok(()));
    }
}
```

### The rules

`validate_skills()` checks the rules deckwatch applies when the plugin
loads:

- the name: lowercase letters, digits and single hyphens, at most 64
  characters, starting with `<metadata.name>-`, and unique among the
  plugin's skills;
- a `SKILL.md` at the root, with `name` and `description` (at most 1,024
  characters) in its frontmatter;
- text files only, at relative paths inside the skill (no `..`, no hidden
  files), at most 512 files;
- at most 100 KB per file, 400 KB per skill, and 1 MB for all of a plugin's
  skills, which `metadata()` returns inline.

Deckwatch also parses the frontmatter as YAML (the SDK's check reads only
`name`, `description` and `compatibility`), so keep it to plain strings.

### What deckwatch does with them

- Each entry of `skills` is read on its own: a malformed one is dropped with
  a `plugin.output_invalid` warning, and the rest of `metadata()` (config
  schema, resources, other skills) still loads.
- A skill that breaks a rule is left out with a `plugin.output_invalid`
  warning naming every rule it breaks; one named like a built-in skill
  (a plugin named `deploy` sending `deploy-app`) with `plugin.policy_rejected`.
  The warnings show on the plugin's status, in the Problems view, and in the
  MCP `enable_plugin` response.
- Served at `skill://<name>/SKILL.md` and `skill://<name>/<path>`, with
  digests of the exact bytes the plugin sent.
- Built-in skills win a name clash; between plugins, or two configured
  instances of one plugin, the first in the settings order wins. At most 100
  skills are served in all.
- A plugin's skills go away when it's disabled or removed, and change when
  it's reloaded with a new binary.

---

## Events, warnings and errors

Everything a plugin call reports is turned into **plugin events**, each with a
severity (`info`, `warning` or `error`), a code, a message, and optionally a
resource id, a Kubernetes object, a `retryable` flag and a hint:

- **From the plugin.** Structured `events` (SDK 0.10.0, `PluginEvent`) on
  `PluginResult`, `ResourceProvisionResult` and `ResourceDeprovisionResult`.
  Use codes of the form `<plugin-name>.<code>`. The legacy `errors`,
  `warnings` and deprovision `message` strings still work and become events
  with code `plugin.unspecified`; the SDK's copies of structured events in
  those fields are recognised and reported once.
- **From deckwatch.** Failures it detects itself, with reserved codes:
  `plugin.fetch_failed`, `plugin.checksum_mismatch`, `plugin.load_failed`
  (bad module, missing export, `min_deckwatch_version`), `plugin.trap` (a
  panic), `plugin.timeout` (the call ran past its [time limit](#time-limit)),
  `plugin.output_invalid` (the message names the field, e.g.
  `env_vars[1].name`), `plugin.k8s_apply_failed` and
  `plugin.policy_rejected`, plus the informational `plugin.fields_released`
  (the reconciler removed what an application's provisioned resources had
  added to a workload, because none are left). A plugin can't use the
  `plugin.*` namespace: such codes are moved under the plugin's name.

Where they show up:

- **The response of the action that ran the plugin**, warnings included even
  when it succeeds: `plugin_events` on deployment create and update,
  application create (its starter Deployment), and provision and refresh;
  `{message, plugin_events, kubernetes_resource_deletions}` from deprovision
  (the `message` is what the plugin says it did and didn't clean up). A
  `provision()` that fails outright returns 502 with the events. The MCP
  tools `create_deployment`, `update_deployment`, `create_application`,
  `provision_resource`, `refresh_resource`, `deprovision_resource`,
  `validate_plugin` and `enable_plugin` return them too, inside a fence that
  marks them as untrusted text.
- **Plugin status**: the current state of every call target (a provisioned
  resource, a plugin's `apply()` for an application, or the plugin's own
  load): healthy, degraded or failing, the latest events, when the current
  run of failures started, how many calls in a row failed, and the last
  success. The application and plugin pages show it as badges, and
  **Problems** in the top bar (shown while anything is failing or degraded)
  lists every failing or degraded target. The API is `GET /api/plugin-status`
  (filter with `health=failing,degraded`, `plugin`, `namespace`),
  `GET /api/namespaces/{ns}/applications/{name}/plugin-status` and
  `GET /api/plugins/{name}/status`. It holds current state only: a row is
  replaced on every call, and removed with its resource, its application, or
  when the plugin is disabled or removed. The reconcile loop records one
  `apply()` outcome per plugin and application per cycle, the worst across
  the application's Deployments.
- **Kubernetes Events** on the affected Deployments, from reporting
  controller `deckwatch` (events.k8s.io/v1, through kube-rs `Recorder`).
  They show up in `kubectl describe deployment`, deckwatch's event views and
  MCP `get_events` (fenced as untrusted text there). Reasons:

  | Reason | Type | When |
  |---|---|---|
  | `PluginApplyFailed` | Warning | `apply()` failed or reported an error (deployment create/update, reconcile) |
  | `PluginApplyWarning` | Warning | `apply()` reported a warning |
  | `PluginProvisionFailed` | Warning | `provision()` failed or reported an error (provision, refresh, status polling) |
  | `PluginProvisionWarning` | Warning | `provision()` reported a warning |
  | `PluginProvisioned` | Normal | an operator's provision or refresh worked |
  | `PluginDeprovisionFailed` | Warning | `deprovision()` failed or reported an error |
  | `PluginDeprovisioned` | Normal | `deprovision()` worked; the note is its message |
  | `PluginRecovered` | Normal | a failing target works again |
  | `PluginFieldsReleased` | Normal | the reconciler removed what provisioned resources had added to a workload |

  The action carries the event code (e.g. `Apply plugin.trap`). The same
  Event on the same workload is published at most every 5 minutes, and the
  Recorder folds repeats into a series, so a persistent failure is one Event
  whose count goes up (`kubectl describe` shows `(x12 over 1h)`). Provision
  and deprovision Events go on every Deployment of the application. The
  chart's ClusterRole grants `create` and `patch` on `events.k8s.io` events;
  set `POD_NAME` (the chart does) to fill `reportingInstance`.
- **Notifications** (`plugin_failing`, `plugin_recovered`), once per
  transition into or out of failing, never on every reconcile. See
  [notifications](SETTINGS.md#configuring-notifications).
- **The logs**, as `plugin event:` lines inside the call's `plugin {export}`
  span, next to the plugin's own `log_*` output (target `extism::pdk`).
- **Traces**: when deckwatch exports traces (`OTEL_EXPORTER_OTLP_*`), each
  call's `plugin {export}` span is exported, and the plugin gets its
  `trace_context`.

Plugin text is untrusted. Before deckwatch returns, logs or stores it, it
masks the values it passed the plugin for `secret` config fields (in any form:
plain, the stored ciphertext, JSON-escaped or percent-encoded), redacts
credentials in URLs, strips control characters, puts each message on one line
and caps it at 2 KB, and keeps at most 20 events per call. Logging is rate
limited per plugin; what's over the limit is dropped and counted in
`deckwatch_plugin_events_dropped_total`.

When deckwatch exports traces, `PluginContext`, `ResourceProvisionRequest`
and `ResourceDeprovisionRequest` carry `trace_context`, a W3C `traceparent`
for the call. Forward it with the SDK's `trace_headers()` so the plugin's own
API calls join the trace.

---

## Security considerations

### WASM sandboxing

Plugins run in extism, on wasmtime, with WASI off: no filesystem, no sockets, no environment, no system clock. What a plugin can use:

- **Its input, output and config.** JSON in (the `PluginContext`, or the provision or deprovision request) and JSON out (the `PluginResult`, or the provision or deprovision result). Config comes through `extism_pdk::config::get`: the settings entry's `config`, and for `apply()`, `provision()` and `deprovision()` also `CURRENT_TIMESTAMP` and the values of the `inherit_env_keys` and `inherit_env_file_keys` the plugin is configured with (deckwatch's own secrets are refused there).
- **HTTP, only to `allowed_hosts`.** extism's HTTP host function (`extism_pdk::http::request`) sends a request only when its host matches one of the plugin's `allowed_hosts` patterns, such as `*.amazonaws.com`; with an empty list, every request is refused. extism checks only the first request's host and then follows redirects to any host ([#318](https://github.com/alexconrey/deckwatch/issues/318)), so `allowed_hosts` doesn't guarantee where a request ends up. Requests count toward the call's [time limit](#time-limit).
- **The `now` host function**, imported from `extism:host/user`, which returns the current Unix time in seconds. `std::time::SystemTime::now()` panics in `wasm32-unknown-unknown`.
- **extism's other built-in host functions**, such as plugin variables and log lines (`extism_pdk::info!` and the other level macros).

A plugin cannot read or write files, open its own connections, read the deckwatch process's environment except the variables it is configured to inherit, or call any other host function. The [SDK README](https://github.com/alexconrey/deckwatch-plugin-sdk#the-sandbox) describes the sandbox in more detail.

### Supply chain

- **Pin to immutable refs.** Use GitHub Release assets with a specific version tag rather than a branch name. A branch can be force-pushed; a published release asset cannot be changed once uploaded.
- **Audit plugin code before deploying.** Deckwatch executes whatever WASM you configure. Treat plugin repos with the same scrutiny as a direct dependency.
- **Private repos for sensitive logic.** If the plugin encodes org-specific topology (internal hostnames, service naming conventions), host it in a private repo with a scoped token.

### Token scope

The `token_secret` used for authenticated fetches only needs read access to the repository contents. For GitHub:
- Classic PAT: `repo` scope (or `public_repo` for public repos)
- Fine-grained PAT: `Contents: Read` permission on the specific repo

Deckwatch uses the token only at startup and on settings PUT — never during deployment operations.

---

## Troubleshooting

### Plugin not loading at startup

Check the deckwatch logs for `failed to fetch plugin WASM`:

```bash
kubectl logs -n deckwatch deploy/deckwatch | grep plugin
```

Common causes:
- `repo`, `ref`, or `path` is wrong — verify the URL manually: `curl -L https://github.com/<repo>/releases/download/<ref>/<path>`
- Private repo with no `token_secret` configured
- Token has insufficient scope
- `use_release: true` but no release exists for the given tag

### deckwatch restarts while plugins load or run

deckwatch fetches and compiles every enabled plugin before it starts serving
HTTP (the `listening` log line). The Helm chart's startup probe gives it 5
minutes; plugins load one at a time, and each download can take up to 30 s. If
the pod's events show `failed startup probe, will be restarted` before
deckwatch has logged `listening`, raise the budget:

```yaml
startupProbe:
  failureThreshold: 120   # 10 minutes, checked every 5 s
```

Once deckwatch is running, plugin calls run on threads of their own, at most 4
at a time, not on the async worker threads that answer HTTP, so a slow or stuck
plugin doesn't hold up the health checks. A call that runs past its
[time limit](#time-limit) fails with `plugin.timeout`.

### Plugin calls fail with `plugin.timeout`

The call ran past its [time limit](#time-limit), 60 s unless
`DECKWATCH_PLUGIN_CALL_TIMEOUT` says otherwise. The message names the export
(`apply()` below) and says how the call ended:

- `apply() was stopped after running past its time limit`: extism stopped
  the call. Usually the plugin was waiting for an HTTP request to a host that
  is slow or doesn't answer; check that its `allowed_hosts` are reachable from
  the deckwatch pod.
- `apply() didn't finish within 65s; deckwatch stopped waiting for it, but it
  may still be running` (65 s with the default limit): the call ran on past
  the limit where extism can't stop it, such as while compiling the plugin.
  deckwatch waits 5 s past the limit, then gives up on the call and frees its
  slot.

If a plugin's calls really need longer, raise `DECKWATCH_PLUGIN_CALL_TIMEOUT`.

### Plugin loaded but not injecting

- Verify the deployment has the annotation the plugin checks for, on the Deployment itself (`metadata.annotations`), not on its pod template
- Check that the annotation value matches exactly (case-sensitive, e.g. `"enabled"` not `"true"`)
- Check the `plugin_events` in the deployment create/update response (the UI shows them after saving; MCP `create_deployment` and `update_deployment` add them to their result), or look for `plugin event:` lines in the deckwatch logs. A `plugin.trap`, `plugin.timeout` or `plugin.output_invalid` code means the plugin failed and was skipped.
- Check how the Deployment was last changed: only [some writes](#which-writes-run-plugins) run plugins.

### Env vars not appearing after update

If a deployment was created before the plugin was loaded, the next update via deckwatch will trigger injection. Alternatively, do a no-op update (e.g. add/remove a label) to force the plugin to run.

### Duplicate injection not happening

This is intentional. If `deckwatch.plugin-env/<name>` or `deckwatch.plugin-sidecar/<name>` annotations already exist on the deployment, deckwatch knows what was previously injected and the "skip if already exists" guard prevents duplicates.

---

## Implementation notes

For developers working on deckwatch itself:

- **`src/plugins.rs`** — plugin fetching, WASM execution via extism (every call goes through `call_export`, the funnel), env/sidecar merge logic
- **`src/plugin_events.rs`** — turning results and failures into plugin events: normalization, secret masking, caps, the LLM fence and the log rate limit
- **`src/handlers/settings.rs`** — `PluginConfig` and `PluginSource` types, background refresh on settings PUT
- **`src/state.rs`** — `AppState.plugins: Arc<RwLock<Vec<LoadedPlugin>>>`
- **`src/handlers/deployments.rs`** — `run_plugins()`, the plugin step of every Deployment create and update deckwatch writes (it calls `apply_plugins()`); `PluginStep::written()` handles what follows the write
- **`src/handlers/mcp_deployments.rs`** — MCP `create_deployment` and `update_deployment` with plugins loaded: mcp-k8s's tool runs with its write held back, then `run_plugins()`, then one write

Plugins are instantiated fresh per deployment operation (not pooled). This avoids thread-safety concerns with extism `Plugin` instances and keeps memory bounded since WASM binaries for a single-function plugin are typically 50–200 KB.

A plugin call blocks its thread: extism runs the export synchronously, and the plugin's HTTP requests wait on that thread. So calls never run on Tokio's async workers, where they would stall every other task, health checks included. The entry points in `src/plugins.rs` (`run_plugin`, `run_provision`, `run_deprovision`, `apply_plugins`, `fetch_plugins` and `fetch_and_validate`) are async and run each call on Tokio's blocking pool, at most 4 at a time, inside the caller's span; the blocking functions are private to the module. Every call's extism manifest carries the time limit (`DECKWATCH_PLUGIN_CALL_TIMEOUT`, held by `PluginTelemetry`), and a caller waits for a call up to the limit plus 5 seconds, then reports `plugin.timeout`; the abandoned call may still be running.
