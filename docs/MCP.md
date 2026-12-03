# MCP Integration — Claude Code + Deckwatch

Deckwatch exposes an [MCP (Model Context Protocol)](https://modelcontextprotocol.io)
server that lets AI coding assistants like Claude Code query your Kubernetes
cluster directly. Connect once, then ask natural-language questions about
deployments, pods, logs, events, and builds — all from your terminal.

## Why MCP?

When you debug a production issue, you typically need two things:

1. **Cluster context** — pod logs, events, deployment status, build history
2. **Source code context** — the actual code causing the issue

Claude Code already has access to your local filesystem. By adding deckwatch
as an MCP server, Claude Code gains access to your cluster context too. It
can correlate a `CrashLoopBackOff` event with the actual code that changed,
read the build logs to understand what was deployed, and suggest fixes that
reference both the error and the source.

## Quick Start

### 1. Register the MCP server

For a local deckwatch instance (k3d, kind, minikube):

```bash
claude mcp add --transport http deckwatch-local http://localhost:8080/mcp
```

For a remote deckwatch instance (on EKS, for example):

```bash
claude mcp add --transport http deckwatch https://deckwatch.your-domain.com/mcp
```

You can register multiple deckwatch instances — one per cluster:

```bash
claude mcp add --transport http deckwatch-staging https://deckwatch.staging.example.com/mcp
claude mcp add --transport http deckwatch-prod https://deckwatch.prod.example.com/mcp
```

### 2. Verify the connection

```bash
claude mcp list
```

You should see your deckwatch server listed with its tools.

### 3. Start using it

In any Claude Code session, ask questions that require cluster context:

```
> why is my-app in the default namespace crashing?

> show me the last 50 lines of logs for pod nginx-abc123 in staging

> what deployments are running in the production namespace?

> show me the gitops build history for hello-world

> what events happened in the default namespace in the last hour?
```

Claude Code will automatically call the appropriate deckwatch MCP tools to
fetch the information, then combine it with your local source code to provide
a complete diagnosis.

## Available Tools

Deckwatch exposes the following MCP tools:

### Cluster Discovery

| Tool | Description | Parameters |
|------|-------------|------------|
| `list_namespaces` | List all namespaces visible to deckwatch | — |
| `list_deployments` | List deployments in a namespace | `namespace` |
| `list_ingresses` | List ingresses with hosts, classes, and addresses | `namespace` |

### Deployment Details

| Tool | Description | Parameters |
|------|-------------|------------|
| `get_deployment` | Full deployment detail — status, replicas, conditions, probes, pods, and ingresses | `namespace`, `name` |
| `get_deployment_history` | ReplicaSet revision history with image/config diffs | `namespace`, `name` |
| `get_events` | Recent Kubernetes events, optionally filtered by resource | `namespace`, `resource_name` (optional) |

### Logs

| Tool | Description | Parameters |
|------|-------------|------------|
| `get_pod_logs` | Fetch pod log history | `namespace`, `pod_name`, `tail_lines` (optional), `container` (optional), `previous` (optional: the container's previous, terminated instance, e.g. in `CrashLoopBackOff`) |
| `get_build_logs` | Fetch logs from a GitOps build Job | `namespace`, `job_name` |

### GitOps & Metrics

| Tool | Description | Parameters |
|------|-------------|------------|
| `get_gitops_status` | GitOps config, last commit SHA, build status | `namespace`, `name` |
| `get_metrics` | Pod CPU and memory usage from metrics-server | `namespace`, `label_selector` (optional) |

### Catalog & Management

| Tool | Description | Parameters |
|------|-------------|------------|
| `create_application` | Create a new deckwatch application with optional seed deployment | `namespace`, `name`, `description` (optional), `template_id` (optional), `create_deployment` (optional, default true) |
| `list_plugins` | List configured plugins with enabled/loaded state, source, and the loaded binary's version and SHA-256 | — |
| `validate_plugin` | Dry-run a plugin from a public GitHub or URL source: checks that it loads, and reports the env var names (never values), sidecars and Kubernetes objects its `apply()` would add. It runs with no git token, no network access and nothing from deckwatch's environment or files | `source`, `config` (optional), `test_namespace`, `test_deployment`, `test_annotations`, `test_labels` (optional) |
| `provision_resource` | Provision a plugin-declared resource for an application (e.g. a Redis or PostgreSQL sidecar); its env vars and sidecars are injected into every deployment in the application | `namespace`, `application_name`, `plugin_name`, `resource_id`, `fields` (optional) |
| `list_application_resources` | List an application's provisioned plugin resources: input fields, state (injected env vars), annotations, and sidecars | `namespace`, `application_name` |
| `list_templates` | List deployment templates (web-app, worker, cron-job, static-site, custom) with payloads | — |
| `configure_gitops` | Enable GitOps for a deployment — polls a git repo, builds images with Kaniko, auto-deploys | `namespace`, `deployment_name`, `repo_url`, `oci_repository`, `branch` (optional), `dockerfile_path` (optional), `docker_context` (optional), `token_secret` (optional), `poll_interval_seconds` (optional) |
| `create_ingress` | Create an Ingress resource (auto-creates backing Service if missing) | `namespace`, `name`, `service_name`, `host` (optional), `service_port` (optional, default 80), `path` (optional, default /), `ingress_class` (optional), `annotations` (optional) |
| `update_ingress` | Update an existing Ingress resource | `namespace`, `name`, `service_name`, `host` (optional), `service_port` (optional), `path` (optional), `ingress_class` (optional), `annotations` (optional) |
| `create_service` | Create a ClusterIP Service with app label selector | `namespace`, `name`, `port` (optional, default 80), `target_port` (optional) |

## Example Workflows

### Diagnosing a crashing deployment

```
> the hello-world deployment in default is showing CrashLoopBackOff. what's wrong?
```

Claude Code will:
1. Call `get_deployment` to see the deployment status and conditions
2. Call `get_pod_logs` to read the crash logs (`previous: true` for the
   instance that crashed)
3. Call `get_events` to see recent events (image pull failures, OOM kills, etc.)
4. Read your local source code to correlate the error with recent changes
5. Suggest a fix with full context

### Investigating a failed GitOps build

```
> the last gitops build for api-server in staging failed. what happened?
```

Claude Code will:
1. Call `get_gitops_status` to see the build status and error message
2. Call `get_build_logs` to read the Kaniko build output
3. Read your local `Dockerfile` and source code
4. Identify the build failure (missing dependency, syntax error, etc.)

### Reviewing deployment history before rollback

```
> show me what changed between the last two revisions of web-frontend in production
```

Claude Code will:
1. Call `get_deployment_history` to list revisions with diffs
2. Show the image, env, and config changes between revisions
3. Help you decide whether to roll back

### Checking resource usage

```
> are any pods in the staging namespace close to their memory limits?
```

Claude Code will:
1. Call `get_metrics` to fetch CPU/memory usage
2. Call `list_deployments` to get the configured limits
3. Compare usage against limits and flag any at-risk pods

### Creating an application from Claude Code

```
> create a new web app called "api-gateway" in the staging namespace
```

Claude Code will:
1. Call `list_templates` to see available templates
2. Call `create_application` with the chosen template
3. Confirm the application was created with its seed deployment

### Adding a sidecar to an application

```
> add a redis cache to the checkout application in staging
```

Claude Code will:
1. Call `list_plugins` to check that a Redis plugin (built from [deckwatch-plugin-redis](https://github.com/alexconrey/deckwatch-plugin-redis)) is configured and loaded
2. Call `provision_resource` with that plugin's name and the resource ID it declares (`cache` for deckwatch-plugin-redis)
3. Call `list_application_resources` to confirm the resource and the `REDIS_URL` env var it injects

Resource IDs come from each plugin's metadata; `GET /api/plugins` lists them
under `resources[].id`. The available sidecar plugins are listed in
[Deployments](DEPLOYMENTS.md#sidecar-containers-plugins).

### Opting a deployment in to a plugin

```
> turn on the vault plugin for the payments deployment in staging
```

Plugins that act on a single deployment check its own annotations
(`metadata.annotations`) for an opt-in key, which the plugin's README names.
Claude Code will:
1. Call `list_plugins` to check that the plugin is loaded
2. Call `update_deployment` with the opt-in key in `annotations`, not
   `pod_annotations` (for a new Deployment, `create_deployment` with it in
   `annotations`). The plugin runs in that same write, and the result ends
   with its events.

`update_deployment`'s `annotations` are merged into the Deployment's: keys
given are added or replaced, other keys are kept, and a `null` value removes
a key. They don't change the pod template, so an update of only `annotations`
rolls out new pods only if a plugin changes them. `pod_annotations` and
`update_deployment_annotations` (which merges the keys it's given into them)
set the pod template's annotations, which plugins don't read. See
[Opt-in annotations](PLUGINS.md#opt-in-annotations).

`create_deployment` and `update_deployment` refuse changes to the annotations
deckwatch keeps its own bookkeeping in, as the REST API does.
`update_deployment` reads the Deployment first when the call names one of
them, so one sent back with the value it has is accepted.

### Setting up GitOps for a deployment

```
> enable gitops for my-api in staging, watch https://github.com/org/my-api on the main branch, push images to ghcr.io/org/my-api
```

Claude Code will:
1. Call `configure_gitops` with the repo URL, branch, and OCI repository
2. Confirm the GitOps pipeline is configured
3. Deckwatch will begin polling for new commits and building images automatically

## Configuration

### Authentication

The MCP endpoint is never authenticated. `/mcp` is outside deckwatch's
authentication layer, so MCP clients need no token, even with Entra
authentication on ([#361](https://github.com/alexconrey/deckwatch/issues/361)).
Anyone who can reach it can call every tool it lists, with deckwatch's
service account behind them. Restrict who can reach deckwatch at the
network level, and use the [guardrails](#guardrails) and the namespace
allowlist below to limit what the tools may do. See [AUTH.md](AUTH.md).

### Namespace Scoping

The MCP server respects deckwatch's namespace restrictions. If deckwatch is
configured with `DECKWATCH_NAMESPACES=staging,production`, the MCP tools
will only return data from those namespaces. With an allowlist, the tools
also refuse anything that would reach other namespaces:

- `create_namespace`, `update_namespace` and `delete_namespace` refuse
  namespaces outside the list;
- `watch_resource` and `list_custom_resources` on a namespaced kind, and
  `list_csistoragecapacities`, refuse to run without a `namespace` (it would
  mean every namespace);
- `drain_node` refuses, before cordoning, when it would evict pods outside
  the list;
- `can_i` and `list_my_permissions` refuse other namespaces;
- `get_custom_resource`, `update_custom_resource` and
  `delete_custom_resource` require `namespace` for namespaced kinds.

### Multiple Clusters

Register one MCP server per deckwatch instance. Use descriptive names to
distinguish them:

```bash
claude mcp add --transport http dw-dev http://localhost:8080/mcp
claude mcp add --transport http dw-staging https://deckwatch.staging.example.com/mcp
claude mcp add --transport http dw-prod https://deckwatch.prod.example.com/mcp
```

When asking Claude Code a question, specify which cluster you mean:

```
> use dw-staging to check if api-server is healthy
```

### Removing a Server

```bash
claude mcp remove deckwatch-local
```

## Guardrails

The Kubernetes tools come from the embedded
[mcp-k8s](https://github.com/alexconrey/mcp-k8s) library (v0.8.1), which
checks what agents create, keeps Secret values back, and refuses privileged
certificate approvals. Deckwatch turns these guardrails on, but keeps
`apply_manifest` available. An admin changes them in **Settings → MCP Tuning
→ Kubernetes tool guardrails**; they are stored as `mcp_tuning.guardrails`
in the settings (`GET`/`PUT /api/settings`). `tools/list` and every
`tools/call` read them, so a change applies from the next request, without a
restart. MCP clients pick up a changed tool list when they reconnect
(deckwatch doesn't send `notifications/tools/list_changed`). Every change is
audit-logged as `mcp_tuning.guardrails.<field>`.

| Setting | Default | What it does |
|---|---|---|
| `workload_policy` | `restrictive` | `restrictive`: the typed create and update tools (`create_pod`, `create_deployment`, `update_deployment`, `create_service`, the RBAC tools, ...) and the custom resource tools refuse privileged containers, privilege escalation, host namespaces, `hostPath` volumes, host ports, capabilities beyond the container runtime's defaults, risky volume types (nfs, inline csi, gitRepo, ...), Unconfined seccomp or AppArmor profiles, NodePort, LoadBalancer and ExternalName Services and `externalIPs`, ingress snippet annotations, RBAC escalation and pod-security namespace labels set to `privileged`. An update is checked with a server-side dry run, so updating a workload that already breaks a rule is refused too. Deckwatch's own ingress tools apply the ingress rules too (see below). `permissive`: every workload guardrail off, as with mcp-k8s 0.5. |
| `exceptions` | none | Rules `restrictive` lets through anyway (see below). Ignored in permissive mode. |
| `allowed_custom_resource_groups` | none | API groups whose custom resources `create_custom_resource` and `update_custom_resource` may write, such as `cert-manager.io`, or `*` for any. With none, custom resource writes are refused: an operator can turn a custom resource into pods or RBAC objects. Built-in groups such as `apps` are refused here, since the typed tools write those kinds. Cluster-scoped custom resource kinds stay refused in restrictive mode. Ignored in permissive mode, which allows every group. Reads are never affected. |
| `allow_privileged_csr` | `false` | Lets `approve_csr` approve CertificateSigningRequests for `system:masters`, any other `system:` user or group (nodes, control-plane components, service accounts, `system:anonymous`), and requests it can't parse. Such a certificate can act as cluster-admin or as a node. A node's request for its own serving certificate is approved either way. Applies in both modes. |
| `apply_manifest_enabled` | `true` | Lists and serves `apply_manifest`, a server-side apply of any manifest (YAML or JSON). It **bypasses the workload guardrails**: only the namespace allowlist applies, so it can create anything deckwatch's service account may. It carries the MCP `destructiveHint`, so clients such as Claude Code ask the user before each call, and its description tells agents to use it only when the user asks. Off: it isn't listed, and a call is refused with an error naming this setting. |
| `secret_decode_enabled` | `false` | Lets `get_secret` return decoded values (`decode: true`) and `get_resource_json` return a Secret's `data`. The values then end up in the agent's context and the MCP client's transcript. Off: `get_secret` refuses `decode: true` with an error naming this setting, and `get_resource_json` leaves out `data`, `stringData` and the `kubectl.kubernetes.io/last-applied-configuration` annotation. |
| `secure_defaults` | `true` | The typed create tools fill in `runAsNonRoot: true`, the RuntimeDefault seccomp profile, `allowPrivilegeEscalation: false`, all capabilities dropped, and `automountServiceAccountToken: false` unless `service_account_name` is set, when the call doesn't set them. These are defaults, not rules: an image that must run as root needs `security_context: {"run_as_non_root": false}`. Applies in both modes. |

The `exceptions` are mcp-k8s's names for the rules, the same names its error
messages use:

| Exception | Lets through |
|---|---|
| `allow_privileged` | Privileged containers, and namespaces labelled with the privileged Pod Security level |
| `allow_privilege_escalation` | `allowPrivilegeEscalation: true` |
| `allow_host_namespaces` | `hostNetwork`, `hostPID` and `hostIPC` |
| `allow_host_path` | `hostPath` volumes |
| `allow_host_ports` | `hostPort` on container ports |
| `allow_unconfined` | Unconfined seccomp or AppArmor, custom SELinux options, unsafe sysctls |
| `allow_node_port` | NodePort Services |
| `allow_load_balancer` | LoadBalancer Services and cloud load-balancer annotations |
| `allow_external_services` | ExternalName Services and `externalIPs` |
| `allow_ingress_snippets` | ingress-nginx `*-snippet` annotations and nginx configuration in annotation values |
| `allow_rbac_escalation` | `escalate`, `bind` and `impersonate` verbs, wildcards, aggregation, binding cluster-admin or anonymous subjects, service account token Secrets |

mcp-k8s has more settings than deckwatch exposes: lists of extra
capabilities, volume types, allowed image registries, ingress annotation
allow and deny lists, and kinds the custom resource tools may write despite
being refused by default (cluster-scoped kinds, for example). A rejection
that names one of them can only be lifted with the permissive policy, or by
applying the object with `apply_manifest`. mcp-k8s's per-resource action
switches (its read-only mode) aren't exposed either: every action is
allowed.

Deckwatch serves its own ingress tools, with its ingress templates. They
check what they write with mcp-k8s's ingress rules, as mcp-k8s's own
ingress tools do: no `*-snippet` annotations, no nginx configuration (`;`,
braces, quotes, `_by_lua`, ...) in `nginx.ingress.kubernetes.io/*` values,
plain http(s) URLs in the URL annotations (`auth-url`, ...), and no
characters in a path that can inject proxy configuration. The
`allow_ingress_snippets` exception, or the permissive policy, lets these
through.

- `create_ingress` checks the Ingress with the template's annotations
  merged in, and `update_ingress` checks the whole Ingress as it will be
  written. A refused Ingress leaves nothing behind: the backend Service is
  created only after the check.
- `create_application` with `ingress_host` checks its Ingress, with the
  template's annotations, before it creates anything. If the Ingress then
  fails, the call fails too, and says that the application was created.
- `create_ingress_template` and `update_ingress_template` check the
  template's annotations, as every Ingress created from it will carry them,
  so a template can't hold what the policy refuses. A template that already
  holds them (saved in the web UI, say) can't be changed over MCP until
  they're gone, and every MCP call that uses it is refused.

`create_deployment` and `update_deployment` also run deckwatch's
[plugins](PLUGINS.md#which-writes-run-plugins), after these checks: a call
they refuse runs no plugin, and what the plugins add to the Deployment is
checked too, before the one write. (The plugins also run on the starter
Deployment of `create_application`, one of deckwatch's own tools, which these
checks don't cover; see below.)

### When a call is refused

The call fails with a message that names the rule: on protocol revision
2025-11-25, a JSON-RPC error (code `-32000`, as for every tool error); on
2026-07-28, a result with `isError: true` (see
[Protocol Details](#protocol-details)). mcp-k8s names its own server's flag
and setting; deckwatch adds the setting to change on deckwatch:

```
rejected by the mcp-k8s workload policy (1 violation):
- spec.type: LoadBalancer Services provision an externally reachable load balancer; an operator can allow this with --allow-loadbalancer (env MCP_K8S_ALLOW_LOADBALANCER=true; library: WorkloadPolicy.allow_load_balancer)
These guardrails apply to every typed tool and the custom resource tools. Don't work around a rejection with another tool (including apply_manifest): report it to the user.
On deckwatch, an admin sets these guardrails in Settings → MCP Tuning → Kubernetes tool guardrails (mcp_tuning.guardrails), not with the mcp-k8s server flags above: allow_load_balancer is an exception to add (mcp_tuning.guardrails.exceptions).
```

The server instructions (in the `initialize` and `server/discover` results)
tell agents to report a refusal to the user rather than work around it, and
to use `apply_manifest` only when the user asks for a raw manifest to be
applied.

### What the guardrails don't cover

- **Deckwatch's own tools, apart from the ingress tools.**
  `create_application`'s starter Deployment and the plugin and GitOps tools
  create objects through deckwatch's own code, which the workload policy
  doesn't check. The ingress rules (see above) don't cover hosts, or other
  controllers' annotations such as ALB IngressGroups.
- **The web UI and the REST API.** The guardrails apply to MCP calls only.
  Ingresses and ingress templates saved in the web UI or through the REST
  API aren't checked, although an MCP call that uses such a template is.
- **`exec_pod`.** Deckwatch serves its own non-interactive `exec_pod`, so
  mcp-k8s's exec limits (since 0.7: a 60 s timeout, a 1 MiB cap per output
  stream, and refusing pods with node-level access) don't apply to it yet.
- **`update_deployment` with only `service_account`.** Deckwatch's
  `update_deployment` hands every other field to mcp-k8s, which checks the
  result; a `service_account`-only update sets `serviceAccountName` itself
  (with the plugins' changes, when plugins are loaded).
- **Kubernetes RBAC is the hard boundary.** The guardrails keep the
  agent-facing tools within sensible limits; they don't replace the RBAC of
  deckwatch's service account, Pod Security Admission or an admission policy
  engine.

## Protocol Details

Deckwatch serves two MCP protocol revisions side by side, on one endpoint,
using Streamable HTTP:

| Revision | How a client uses it | State |
|---|---|---|
| [2026-07-28](https://modelcontextprotocol.io/specification/2026-07-28) | Every request carries its protocol version, client capabilities and client info in `params._meta`. No handshake. | None: each request stands alone |
| [2025-11-25](https://modelcontextprotocol.io/specification/2025-11-25) | An `initialize` handshake first. | A session, for labelling requests only |

Clients don't configure anything: deckwatch decides per request. A request
whose `params._meta` has `io.modelcontextprotocol/protocolVersion` is a
2026-07-28 request; everything else, `initialize` included, is served per
2025-11-25 exactly as before deckwatch supported 2026-07-28.

- **Endpoint:** `POST /mcp` (`GET` and `DELETE` get `405 Method Not Allowed`:
  there is no standalone stream)
- **Protocol:** JSON-RPC 2.0
- **Content-Type:** `application/json`
- **Arguments:** deckwatch's own tools check a call's `arguments` against the
  tool's `inputSchema` before running it. An argument the schema doesn't
  declare, a missing required argument, or a value of the wrong type or
  outside its allowed values is refused with an error naming it (`null` counts
  as leaving an optional argument out). The mcp-k8s tools, including the
  four deckwatch serves itself (`create_deployment`, `update_deployment`,
  `apply_manifest`, `exec_pod`), aren't checked this way; mcp-k8s's typed
  workload, Service and Ingress tools refuse unknown arguments themselves.
- **Tools offered:** `tools/list` offers the tools deckwatch serves under the
  current [guardrail settings](#guardrails), each once (`apply_manifest` only
  while it is on), in the same order on both revisions. On 2026-07-28 a few
  descriptions also point at a [skill](#steering). mcp-k8s's
  multi-cluster tools (`list_clusters`, `switch_cluster`,
  `get_active_cluster`) aren't offered: only the standalone mcp-k8s server
  serves them, and a deckwatch instance manages the cluster it runs in.
- **Instructions:** the server instructions are the same on both
  revisions, in the `initialize` result and in the `server/discover` result:
  deckwatch's rules, pointers to the [skills](#skills), your
  [MCP Tuning](#mcp-tuning--org-specific-guidance) global guidance, guidance
  for the Kubernetes tools, the plugins' MCP Tuning blocks, and the agent
  feedback note when it's on. See [Steering](#steering).

### 2026-07-28

| Method | Result | Caching hints |
|---|---|---|
| `server/discover` | `supportedVersions` (`2026-07-28`, `2025-11-25`), `capabilities` (`tools`, `prompts`, `resources`, and `extensions` with `io.modelcontextprotocol/skills: {"directoryRead": true}`), `instructions` | `ttlMs: 60000`, `private` |
| `tools/list` | The same tools as on 2025-11-25; six descriptions end with a pointer to their skill (see [Steering](#steering)) | `ttlMs: 60000`, `private` |
| `tools/call` | A tool that runs and fails, or that a guardrail refuses, is a result with `isError: true` and the message as its text, so the agent sees why | none |
| `prompts/list`, `prompts/get` | The two prompts | `prompts/list`: `ttlMs: 300000`, `public` |
| `skills/list`, `skills/get`, `resources/directory/read` | The [Skills](#skills) extension: each skill's frontmatter and a manifest of its files (SHA-256 digests and sizes), and its directories | `ttlMs: 60000`, `private` |
| `resources/list` | Each skill's `SKILL.md` (`skill://<skill>/SKILL.md`) | `ttlMs: 60000`, `private` |
| `resources/read` | A skill's file, at `skill://<skill>/<path>` | `ttlMs: 60000`, `private` |
| `resources/templates/list` | None | `ttlMs: 300000`, `public` |

Every result has `resultType: "complete"` and deckwatch's name and version
under `_meta["io.modelcontextprotocol/serverInfo"]`. `server/discover` and
`tools/list` depend on the settings (the instructions, the guardrails and the
MCP Tuning hints), and the skills on the plugins that are loaded, so clients
may reuse them for a minute and only for themselves; the prompts change only
with deckwatch's version.

`initialize`, `ping`, `logging/setLevel`, `resources/subscribe`,
`resources/unsubscribe` and `subscriptions/listen` don't exist in this
revision: they're method not found, like any unknown method. Deckwatch sends
no change notifications. Its only resources are the skills' files.

**Errors:**

| Situation | Code | HTTP status |
|---|---|---|
| `_meta` missing `io.modelcontextprotocol/clientCapabilities`, or malformed; an `MCP-Protocol-Version` header naming 2026-07-28 on a request without `_meta`; `server/discover` without `_meta` | `-32602` | `400` |
| A protocol version deckwatch doesn't serve this way, including `2025-11-25` (reached through `initialize`) | `-32022` `UnsupportedProtocolVersion`, `data: {"supported": ["2026-07-28", "2025-11-25"], "requested": ...}` | `400` |
| A missing, repeated, malformed or disagreeing `MCP-Protocol-Version`, `Mcp-Method` or `Mcp-Name` header | `-32020` `HeaderMismatch` | `400` |
| Unknown method | `-32601` | `404` |
| Unknown tool or prompt | `-32602` | `200` |
| `skills/get` of an unknown skill, `resources/read` of a URI that names no skill file, `resources/directory/read` of a file | `-32602`, `data: {"uri": ...}` | `200` |

**Headers:** every 2026-07-28 request carries `MCP-Protocol-Version` (equal
to its `_meta` version) and `Mcp-Method` (equal to `method`); `tools/call`
and `prompts/get` also carry `Mcp-Name` (`params.name`), and
`resources/read` carries it with `params.uri`, plain or Base64-encoded
(`=?base64?...?=`). Header names are case-insensitive, values
aren't. A proxy in front of deckwatch must pass these headers through.
Deckwatch sends no CORS headers: non-browser clients and same-origin pages
can send them, and a request a browser marks as coming from another site is
refused with `403`, as on every other endpoint.

**No sessions:** deckwatch issues no `Mcp-Session-Id` on this revision and
ignores one a client sends. Each request's `_meta` names its client, which
labels its telemetry and audit rows.

**Notifications** carrying 2026-07-28 `_meta`, or sent with a 2026-07-28
`MCP-Protocol-Version` header, get `202 Accepted` with no body, and are
dropped.

### 2025-11-25

Unchanged: `initialize`, `notifications/initialized`, `ping`, `tools/list`,
`tools/call`, `prompts/list` and `prompts/get`. Tool errors are JSON-RPC
errors (`-32000`), every response is HTTP `200`, and the
`MCP-Protocol-Version` header isn't checked.

- **Sessions:** a successful `initialize` returns an `Mcp-Session-Id` header,
  which clients send back on later requests. Deckwatch only uses it to label
  those requests with the name and version the client gave in `initialize`
  (see [Which tools were called](#which-tools-were-called)). A missing,
  unknown or expired session id is never refused; sessions are kept in memory
  (up to 1024, forgotten after 7 days unused).

### Testing with curl

```bash
# Discover the server (2026-07-28)
curl -X POST http://localhost:8080/mcp \
  -H 'Content-Type: application/json' \
  -H 'MCP-Protocol-Version: 2026-07-28' \
  -H 'Mcp-Method: server/discover' \
  -d '{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}'

# Call a tool (2026-07-28): Mcp-Name names the tool
curl -X POST http://localhost:8080/mcp \
  -H 'Content-Type: application/json' \
  -H 'MCP-Protocol-Version: 2026-07-28' \
  -H 'Mcp-Method: tools/call' \
  -H 'Mcp-Name: list_namespaces' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_namespaces","arguments":{},"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}'

# The 2025-11-25 requests below need no headers.

# Initialize
curl -X POST http://localhost:8080/mcp \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}'

# List tools
curl -X POST http://localhost:8080/mcp \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}'

# Call a tool
curl -X POST http://localhost:8080/mcp \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_namespaces","arguments":{}}}'

# Get pod logs
curl -X POST http://localhost:8080/mcp \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"get_pod_logs","arguments":{"namespace":"default","pod_name":"my-pod","tail_lines":50}}}'
```

## Skills

Deckwatch serves [Agent Skills](https://agentskills.io/specification):
step-by-step workflows that an agent loads only when a task calls for one.
They're served over MCP with the
[Skills extension](https://modelcontextprotocol.io/extensions/skills/overview)
(`io.modelcontextprotocol/skills`), part of protocol revision 2026-07-28.
Clients on 2025-11-25 don't see them, and get the same rules in the server
instructions.

### Built-in skills

| Skill | Use it when |
|---|---|
| `deploy-app` | Deploying a new application: the application and its Deployment from a template, a Service or an Ingress from deckwatch's ingress templates, GitOps from an HTTPS repository, Secrets in the application's own namespace |
| `app-status` | A health check of an application: its workloads and pods, recent events, builds, plugin health, ingress reachability and resource use |
| `troubleshoot-app` | An application is failing: its workloads, builds or plugins (their events, and the Problems view). Read-only, ending in a root cause and a proposed fix |
| `gitops-builds` | Setting up GitOps, triggering and watching builds, reading build logs, fixing common build failures |
| `safe-rollout` | Changing a running workload (image, environment, configuration, resources, probes) with a pre-flight check, a watched rollout and a rollback plan. It comes with mcp-k8s; deckwatch's copy sends a workload that is already failing to `troubleshoot-app`, since deckwatch doesn't serve mcp-k8s's `troubleshoot-workload` |

The skills name only tools deckwatch serves, and grant nothing: every call
still goes through the [guardrails](#guardrails), the namespace allowlist and
the [audit log](#audit-log). deckwatch's own skills are in the repository's
top-level `skills/` directory, embedded at build time.

### How clients see them

- `server/discover` declares `resources` and the extension, with
  `directoryRead: true`.
- `skills/list` returns each skill's frontmatter and a manifest of its files
  with their SHA-256 digests and sizes; `skills/get` returns one skill by the
  URI of its `SKILL.md`. Clients read the files with `resources/read`, at
  `skill://<skill>/<path>` (for example `skill://deploy-app/SKILL.md`), and
  list a skill's directories with `resources/directory/read`.
  `resources/list` lists each skill's `SKILL.md`.
- Clients check every file against the manifest, and an approval of a skill
  covers its exact files: a changed skill asks for approval again.
- Claude Code (v2.1.331 or later, in interactive sessions) shows them as
  `<server>:<skill>`: `deckwatch:deploy-app` for a server you added as
  `deckwatch`. Team and Enterprise organizations turn MCP skills on in their
  admin settings.

### Plugin skills

A plugin can ship skills of its own in `metadata()` (deckwatch-plugin-sdk
0.10.2; see [Agent Skills in PLUGINS.md](PLUGINS.md#agent-skills)), for
example a provisioning workflow. Deckwatch serves them only while the plugin
is enabled and loaded:

- They appear as soon as the plugin loads, and go away when it's disabled,
  removed or reloaded without them.
- Each skill's name starts with the plugin's `metadata.name` and `-` (for
  example `vault-opt-in` for the `vault` plugin), whatever name the plugin is
  configured under.
- Deckwatch checks them when the plugin loads. A skill it can't serve is left
  out with a warning event on the plugin (the Problems view, the plugin's
  status, and the response of `enable_plugin`): `plugin.output_invalid` for
  a malformed entry or one that breaks the rules (the name prefix, the
  frontmatter, paths, 100 KB per file, 400 KB per skill, 1 MB for all of a
  plugin's skills), and `plugin.policy_rejected` for the name of a built-in
  skill. The rest of the plugin's metadata, and its other skills, still load.
- Names are unique: a built-in skill wins over a plugin's, and when two
  plugins, or two configured instances of one plugin, send the same name,
  the first in the settings order is served. The other is logged as a
  warning.
- At most 100 skills are served in all, built-in ones included, which is
  about what MCP clients show per server. The rest are logged as a warning.

### Steering

The server instructions, which every client gets, keep deckwatch's rules
(check metrics before raising limits, HTTPS for GitOps, Secrets are
namespace-scoped, no hand-made IRSA annotations) and point at the matching
skill: `deploy-app` before deploying or exposing an application, `app-status`
for a health check of an application, and so on, for clients that support
MCP skills. On 2026-07-28, where the skills are served, a few tool
descriptions do the same: `create_application` and `create_ingress` point at
`deploy-app`, `get_application` at `app-status` and `troubleshoot-app`,
`set_gitops` and `trigger_build` at `gitops-builds`, and `update_deployment`
at `safe-rollout`. Clients on 2025-11-25 can't load skills, so their tool
descriptions don't mention them.

Clients may cut long instructions: Claude Code keeps the first 2,048
characters of each server's instructions by default. Deckwatch's rules and
the skill pointers come first and take about 1,100 characters; then come
your global guidance, the Kubernetes tool guidance and the plugins' blocks.
Keep the global guidance short, or put it in the per-group hints, which go
into tool descriptions.

## Troubleshooting

### "Connection refused"

Ensure deckwatch is running and accessible at the URL you registered. For
local instances, check that the port-forward is active:

```bash
kubectl port-forward svc/deckwatch 8080:80 -n deckwatch
```

### "Unknown tool" error

Ensure your deckwatch instance is running v0.1.0 or later. The MCP endpoint
was added in v0.1.0. `get_resource_yaml` was removed with mcp-k8s 0.7: use
`get_resource_json`, which takes the same arguments. `list_clusters`,
`switch_cluster` and `get_active_cluster` aren't served (see
[Protocol Details](#protocol-details)).

### "rejected by the mcp-k8s workload policy"

A [guardrail](#guardrails) refused the call. The message names the rule and
the deckwatch setting that allows it. Ask an admin to add the exception, or
change the request.

### A pod created through MCP doesn't start: "container has runAsNonRoot and image will run as root"

The typed create tools run containers as non-root unless told otherwise
([secure defaults](#guardrails)). For an image that must run as root, pass
`security_context: {"run_as_non_root": false}` in the call, or turn off
**Secure defaults for new workloads**.

### Tools not appearing in Claude Code

Run `claude mcp list` to verify the server is registered. If it shows but
tools don't appear, try removing and re-adding:

```bash
claude mcp remove deckwatch-local
claude mcp add --transport http deckwatch-local http://localhost:8080/mcp
```

### Skills don't show up

- [Skills](#skills) are part of protocol revision 2026-07-28: the client must
  speak it and support the Skills extension. In Claude Code that's v2.1.331
  or later, in an interactive session; Team and Enterprise organizations turn
  MCP skills on in their admin settings. The rules in the server
  instructions apply either way.
- Check what deckwatch serves:

  ```bash
  curl -X POST http://localhost:8080/mcp \
    -H 'Content-Type: application/json' \
    -H 'MCP-Protocol-Version: 2026-07-28' \
    -H 'Mcp-Method: skills/list' \
    -d '{"jsonrpc":"2.0","id":1,"method":"skills/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}'
  ```

- A plugin's skill is missing: the plugin must be enabled and loaded
  (`list_plugins`). Look for `plugin.output_invalid` and
  `plugin.policy_rejected` warnings on the plugin, in the Problems view or in
  the response of `enable_plugin`. A name another plugin already serves, and
  skills over the limit of 100, are logged as warnings.

### 404 from DRA, VolumeAttributesClass or other alpha/beta tools

The upstream mcp-k8s tools for alpha and beta APIs use the newest version in
the Kubernetes 1.33 API types that deckwatch is built with: DRA
(`list_resourceclaims`, `list_resourceslices`, `list_deviceclasses`, …) uses
`resource.k8s.io/v1beta2`, VolumeAttributesClass `storage.k8s.io/v1beta1`,
ClusterTrustBundle and LeaseCandidate `v1beta1`, and MutatingAdmissionPolicy,
StorageVersion and StorageVersionMigration `v1alpha1`. Clusters serve those
versions only when they are enabled with `--runtime-config`. A default 1.35
cluster serves only the GA versions, so these tools return the API server's
404 there. IPAddress and ServiceCIDR tools use the GA
`networking.k8s.io/v1` and work on every supported cluster.

### Namespace access denied

The MCP server respects deckwatch's namespace allowlist. If a tool returns
"namespace not allowed", check the `DECKWATCH_NAMESPACES` environment
variable on the deckwatch deployment.

### Which tools were called

Every MCP request is one span and one log line, written by the embedded
mcp-k8s library with the target `mcp_k8s::telemetry`. Deckwatch's own tools
report exactly like the mcp-k8s tools. A `tools/call` logs
`tool call finished` with:

- `gen_ai.tool.name`, `mcp_k8s.outcome` (`ok`, `error`, `denied` or
  `cancelled`) and `duration_ms`;
- `mcp_k8s.action` (`read`, `write`, `delete` or `exec`) and
  `mcp_k8s.decision` (`allowed` or `denied`);
- the target: `k8s.namespace.name`, `mcp_k8s.resource.kind` and
  `mcp_k8s.resource.name`.

Other methods log `request finished`. Argument values and error text are
never logged, except the allowlisted target fields (such as the namespace,
name, kind, image and container): the request span also carries the
argument keys (`mcp_k8s.tool.argument_keys`) and those allowlisted values
(`mcp_k8s.tool.arguments`).

```bash
kubectl logs -n deckwatch deploy/deckwatch | grep '"tool call finished"'
```

Each JSON line includes the fields of its request span. In a session, that
includes the client's name and version from `initialize`
(`mcp_k8s.client.name` and `mcp_k8s.client.version`). The client reports
these itself, so treat them as a label, not as the caller's identity.

### Audit log

Every MCP tool call that writes, deletes or execs, and every call a
guardrail refuses, adds one row to deckwatch's audit log (Settings → Audit
Log, `GET /api/audit`), whether the tool is deckwatch's own or one of
mcp-k8s's. Reads that go through are not audited. A row records:

| Column | Value |
|---|---|
| `source` | `mcp` (`api` for changes made through the UI or REST API) |
| `tool` | The tool called |
| `action` | `write`, `delete`, `exec`, or `read` for a refused read |
| `outcome` | `ok`, `error`, `denied`, or `cancelled` when the client went away mid-call (the change may still have been made) |
| `resource_type`, `resource_name`, `namespace` | The target, such as `deployment` `web` in `prod`. For `apply_manifest`, from the manifest |
| `client_name` | The client's name from `initialize`. **The client reports it itself**, so it labels a call; it doesn't identify the caller |
| `detail` | JSON: the argument keys, the allowlisted argument values (namespace, name, kind, image, container, replicas, ...), the refusing rule, the client's name and version (`"self_reported": true`), the session id, the trace id when deckwatch exports traces, and the duration |
| `user_identity` | Empty until MCP clients authenticate |

Argument values outside that allowlist are never stored: no Secret data, env
values, commands, manifest bodies or plugin config.

The guardrails checked before a call runs are deckwatch's namespace allowlist
(`DECKWATCH_NAMESPACES`, for the namespace a call targets) and mcp-k8s's
permission settings, which include `apply_manifest` being turned off. A
refused call returns the reason as an error and is recorded with `outcome`
`denied` and the rule (`namespace_allowlist`, `apply_manifest:disabled`, or
mcp-k8s's `global:<action>` / `override:<resource>-<action>`).

mcp-k8s refuses some calls itself, while running them: the workload policy,
`approve_csr`'s identity check, and the namespace allowlist for namespace
objects, calls without a namespace and `drain_node` (see
[Guardrails](#guardrails)). These also return the reason as an error, but
their row has `outcome` `error` for now, not `denied`. The request's span and
its `tool call finished` log line do record them as `mcp_k8s.decision`
`denied`, with the rule in `mcp_k8s.denied_rule` (`policy:allow_load_balancer`,
`policy:allow_privileged_csr`, `namespace_allowlist`, ...).

mcp-k8s also emits an `audit` event (`tracing` target `mcp_k8s::audit`) for
each call that writes, deletes or execs, or that was refused. Deckwatch never
logs or exports it, whatever `RUST_LOG` says: it records those calls in
these rows already, with more context (the client, session and trace ids,
allowlisted argument values, cancelled calls), and a second, differently
shaped audit record of every call in the logs would only compete with them.
To follow MCP changes in the logs, select the `tool call finished` lines
whose `mcp_k8s.action` isn't `read` or whose `mcp_k8s.decision` is `denied`.

`port_forward_check` opens a tunnel into the pod, so mcp-k8s counts it as a
write on the pod: its calls are audited, as `write`.

Rows are kept for 365 days and up to 100,000 rows, then pruned hourly. Set
`DECKWATCH_AUDIT_RETENTION_DAYS` and `DECKWATCH_AUDIT_MAX_ROWS` (Helm
`audit.retentionDays`, `audit.maxRows`; `0` turns a limit off).

### MCP activity page

**MCP** in the top bar opens the MCP activity page. For the last hour, 24
hours or 7 days, **Changes and denials** lists the MCP audit rows above,
newest first, filterable by action, outcome and client. They come from
deckwatch's database, so the page works without Prometheus or Grafana. The
client column says what the client said about itself (`client says
claude-code 2.1.0`), never who made the call. A **View trace** link appears
when deckwatch exports traces (the row has a trace id) and a tracing UI is set
in Settings → Observability (`tracing.ui_url`).

The rows come from `GET /api/audit`, which filters on `source`, `action`,
`tool`, `client`, `outcome`, `resource_type`, `namespace` and `since`, and
returns pages newest first (`order=asc` for oldest first) linked by
`next_cursor`.

Tool call rates, errors, denials and latency are in Grafana ([Metrics in
Grafana](#metrics-in-grafana)). **Open in Grafana** opens the MCP dashboard
over the window the page shows, at
`<grafana_url>/d/<uid>?from=now-24h&to=now`. Set the Grafana URL in
**Settings → Observability** (`observability.grafana_url`, the base URL your
browser opens Grafana at). The uid is `deckwatch-mcp`, the bundled dashboard's,
unless you set `observability.grafana_mcp_dashboard_uid` because you imported
it under another one. Both apply as soon as they are saved, and changes are
written to the audit log. Without a Grafana URL, the page says where to set
it.

### Metrics in Grafana

deckwatch doesn't chart MCP metrics itself: the Grafana dashboards in the
repository's `dashboards/` directory do. Their MCP panels read the
OpenTelemetry histogram `mcp.server.operation.duration`, one observation per
MCP request, which deckwatch exports over OTLP for its own tools and the
mcp-k8s tools alike (see
[TRACING.md](TRACING.md#105-mcp-requests)). One metric covers every tool
call, so nothing is counted twice or missed.

**1. Send deckwatch's metrics to Prometheus.** Prometheus 3 accepts OTLP when
it runs with `--web.enable-otlp-receiver`. Set **Settings → Observability →
OTLP metrics endpoint** (`observability.otlp_metrics_endpoint`) to its
receiver, such as `http://prometheus.monitoring:9090/api/v1/otlp/v1/metrics`,
or set `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT`, and restart deckwatch. The
dashboards expect Prometheus's default name translation:

```yaml
# prometheus.yml
otlp:
  translation_strategy: UnderscoreEscapingWithSuffixes  # the default
```

The histogram then arrives as `mcp_server_operation_duration_seconds_bucket`,
`_sum` and `_count`, with the labels `mcp_method_name`, `gen_ai_tool_name`,
`gen_ai_operation_name`, `error_type`, `mcp_k8s_action` (`read`, `write`,
`delete` or `exec`) and `mcp_k8s_decision` (`allowed` or `denied`). A denied
call has `mcp_k8s_decision="denied"` and `error_type="permission_denied"`,
whichever guardrail refused it: deckwatch's namespace allowlist, or mcp-k8s's
permission settings or workload policy. (The audit log records refusals
inside mcp-k8s with `outcome` `error` for now, so the MCP activity page's
`denied` filter shows fewer calls than the dashboards' denied panels count.)

**The `job` label.** The OTLP receiver sets `job` from deckwatch's resource:
`<service.namespace>/<service.name>`, or just `<service.name>` without a
namespace. The service name is `deckwatch` (`OTEL_SERVICE_NAME`, Helm
`telemetry.otlp.serviceName`), so the job is `deckwatch` unless you set
`service.namespace` (in `OTEL_RESOURCE_ATTRIBUTES`, or Helm
`telemetry.otlp.resourceAttributes`). Every MCP panel filters on the
dashboards' **Job (OTLP)** variable, `deckwatch` by default, so a standalone
mcp-k8s that exports the same histogram to the same Prometheus doesn't show
up in deckwatch's panels. Pick deckwatch's job there, and save the dashboard,
if it isn't `deckwatch`.

`service.instance.id` becomes the `instance` label. deckwatch sets it to the
pod name (the `POD_NAME` variable, which the chart sets), so with more than one
replica, each pod's series stay apart. Without `POD_NAME` it uses `HOSTNAME`,
and without either, a random UUID chosen at startup. A `service.instance.id`
you set in `OTEL_RESOURCE_ATTRIBUTES` (Helm
`telemetry.otlp.resourceAttributes`) still wins.

**2. Import the dashboards.** In Grafana, **Dashboards → New → Import**,
upload each file from `dashboards/` and pick your Prometheus data source:

| File | uid | Shows |
|---|---|---|
| `deckwatch-mcp.json` | `deckwatch-mcp` | MCP requests and tool calls: rates, latency, errors, denials, by tool and action |
| `deckwatch-overview.json` | `deckwatch-overview` | Deployments, the HTTP and Kubernetes APIs, GitOps, audit events, the frontend, and an AI / MCP row |
| `deckwatch-infrastructure.json` | `deckwatch-infrastructure` | The deckwatch container and pod, and plugins |

Keep the uids: the MCP activity page links to `deckwatch-mcp` unless you set
another one. The MCP panels read the OTLP histogram; the rest read deckwatch's
Prometheus `/metrics` (scraped through the chart's ServiceMonitor, see
[METRICS.md](METRICS.md)), cAdvisor and kube-state-metrics.

**Rates.** deckwatch exports metrics every 60 seconds by default
(`OTEL_METRIC_EXPORT_INTERVAL`, in milliseconds). The MCP panels set a
one-minute minimum step, so Grafana's `$__rate_interval` always spans several
exports. If you export less often, raise the panels' minimum step to match.
The tables and the pie chart count calls over the dashboard's time range.

deckwatch's Prometheus `/metrics` still has its own MCP counters:
`deckwatch_mcp_tool_calls_total{tool,status}` counts the calls deckwatch serves
itself (and calls a guardrail refused, as `status="denied"`), and
`deckwatch_mcp_requests_total{method,status}` counts requests on both protocol
revisions (a tool that fails counts as `error` on either), with methods
outside the MCP specification labelled `_OTHER`. The counters the mcp-k8s
library kept for the calls it runs (`mcp_k8s_tool_calls_total` and
`mcp_k8s_tool_call_duration_seconds`) are gone from `/metrics`: mcp-k8s 0.7
deprecated them, along with the standalone server's `mcp_requests_total`, and
0.8 removed them. Use the OTLP histogram, which counts every call once.

---

## MCP Tuning — org-specific guidance

Deckwatch can inject operator-defined guidance into MCP tool descriptions so
the AI follows your organization's conventions automatically — without you
having to repeat them in every prompt.

### How it works

At `tools/list` time, deckwatch appends configured hints to the `description`
field of tools in that resource group. The AI only sees the namespace hint when
namespace tools are in scope, deployment hints when deployment tools are in
scope, and so on. Nothing is injected into unrelated interactions.

### Configuring hints

Go to **Settings → MCP Tuning** and fill in the groups you want to enforce.
The same page holds the Kubernetes tool [guardrails](#guardrails).

| Group | When it fires |
|---|---|
| Global | Every MCP client (the server instructions: the `initialize` and `server/discover` results, after deckwatch's rules and skill pointers; see [Steering](#steering)) |
| Namespaces | Namespace creation, listing, application creation |
| Deployments | Deployment CRUD, scaling, restarts |
| Applications | Application creation, listing, restarts, scaling, templates |
| GitOps & Builds | GitOps config, build triggers, build logs |
| Ingresses | Ingress CRUD, ingress template management |
| Pods | Pod listing, log streaming, exec |
| Secrets | Secret CRUD |
| Nodes | Node listing, cordon/drain operations |
| Storage | PVC and StorageClass management |
| Plugins | Plugin lifecycle (enable, disable, validate), application associations, provisioned resources |

### Example: team-based namespace enforcement

In **Settings → MCP Tuning → Namespaces**:

> *"This org uses team-based Kubernetes namespaces (e.g. team-platform,
> team-rad, team-avionics). When creating applications or suggesting where to
> deploy, always use an existing team namespace rather than creating a new one.
> Ask which team owns this work before proceeding."*

After saving, Claude will follow this convention any time it touches
`create_namespace`, `create_application`, or `list_namespaces` — without
the user needing to mention it.
