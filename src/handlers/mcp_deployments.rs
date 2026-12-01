//! MCP `create_deployment` and `update_deployment` with deckwatch's plugin
//! step (#283).
//!
//! Both are mcp-k8s's typed tools. With no plugin loaded, deckwatch hands the
//! call to mcp-k8s as it is. With plugins loaded, mcp-k8s's tool still builds,
//! validates and policy-checks the change, but its one write is held back
//! ([`hold_write`]): reads and server-side dry runs reach the API server, and
//! the write is kept instead of sent. Deckwatch then runs the same plugin step
//! as the REST handlers ([`deployments::run_plugins`]) and makes the write
//! itself, with the plugins' changes in it, so the Deployment is written once
//! and rolls out once:
//!
//! - **create:** the plugins run on the Deployment mcp-k8s built, and the
//!   result is created.
//! - **update:** the plugins run on the result of mcp-k8s's dry run, which
//!   its guardrails checked, and their changes join mcp-k8s's strategic merge
//!   patch ([`PluginChanges`]). The patch carries the dry run's
//!   resourceVersion, so a concurrent change fails the write (409); the whole
//!   update is then tried again. An update of only the ServiceAccount is
//!   deckwatch's own patch, unchecked as without plugins, dry-run the same way.
//!
//! A request the guardrails refuse never reaches a plugin. What the plugins
//! add is checked against the guardrails too before the write. After the
//! write, plugin status, Kubernetes objects, ServiceAccounts and events are
//! handled exactly as for REST ([`deployments::PluginStep::written`]).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::http::{header, Method, Request, Response, StatusCode};
use bytes::Bytes;
use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::core::v1::{Container, EnvVar, PodSpec, Volume, VolumeMount};
use kube::api::{Patch, PatchParams, PostParams};
use kube::client::Body;
use mcp_k8s::permissions::ActionPermissions;
use mcp_k8s::policy::{Source, WorkloadPolicy};
use serde_json::{Map, Value};

use super::deployments;
use super::mcp::with_plugin_output;
use crate::metrics::K8sTimer;
use crate::plugins::Trigger;
use crate::state::AppState;

/// How many times an update is tried when the Deployment changes between
/// mcp-k8s's dry run and the write, as mcp-k8s's own updates do.
const CONFLICT_RETRIES: u32 = 5;

/// The content type of a strategic merge patch.
const STRATEGIC_MERGE_PATCH: &str = "application/strategic-merge-patch+json";

/// MCP `create_deployment` with plugins loaded: the Deployment mcp-k8s
/// builds and checks, with the plugins' changes, created once.
pub(super) async fn create(
    state: &AppState,
    perms: &ActionPermissions,
    args: &Value,
) -> Result<String, String> {
    let held = hold_write(state, perms, "create_deployment", args).await?;
    if held.method != Method::POST {
        return Err(held.unexpected("create_deployment"));
    }
    let mut deployment: Deployment = parse(&held.body, "the Deployment")?;
    let ns = deployment
        .metadata
        .namespace
        .clone()
        .ok_or("mcp-k8s built a Deployment without a namespace")?;
    let api = state.deployments_api(&ns).map_err(|e| e.to_string())?;

    let built = deployment.clone();
    let plugins =
        deployments::run_plugins(state, &ns, &mut deployment, Trigger::DeploymentCreate).await;
    if deployment != built {
        mount_plugin_account_token(args, &built, &mut deployment);
        check_plugin_result(perms.workload_policy(), &deployment)?;
    }

    let t = K8sTimer::new("deployments", "create");
    let created = api.create(&PostParams::default(), &deployment).await;
    t.finish(created.is_ok());
    let created = created.map_err(|e| e.to_string())?;
    let text = summary(&created)?;
    let events = plugins.events();
    plugins.written(state, &ns, &created);
    Ok(with_plugin_output(text, &events))
}

/// What an MCP `update_deployment` with plugins loaded changes.
pub(super) enum Update<'a> {
    /// What mcp-k8s's `update_deployment` makes of these arguments: its
    /// patch, checked against the guardrails by its dry run.
    McpK8s(&'a Value),
    /// Only the ServiceAccount, which deckwatch sets itself, without the
    /// guardrails, as it does with no plugin loaded.
    ServiceAccount {
        namespace: &'a str,
        name: &'a str,
        service_account: &'a str,
    },
}

/// MCP `update_deployment` with plugins loaded: the update's patch, plus the
/// plugins' changes to what it produces, sent once.
pub(super) async fn update(
    state: &AppState,
    perms: &ActionPermissions,
    update: Update<'_>,
) -> Result<String, String> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        // What the patch produces, from a server-side dry run, and the patch
        // with that result's resourceVersion as its precondition.
        let (preview, mut patch) = match &update {
            Update::McpK8s(args) => mcp_k8s_update(state, perms, args).await?,
            Update::ServiceAccount {
                namespace,
                name,
                service_account,
            } => service_account_update(state, namespace, name, service_account).await?,
        };
        let (Some(ns), Some(name)) = (
            preview.metadata.namespace.clone(),
            preview.metadata.name.clone(),
        ) else {
            return Err(
                "the dry run returned a Deployment without a namespace or name".to_string(),
            );
        };
        let api = state.deployments_api(&ns).map_err(|e| e.to_string())?;

        let mut planned = preview.clone();
        let plugins =
            deployments::run_plugins(state, &ns, &mut planned, Trigger::DeploymentUpdate).await;
        if planned != preview {
            if matches!(update, Update::McpK8s(_)) {
                check_plugin_result(perms.workload_policy(), &planned)?;
            }
            PluginChanges::between(&preview, &planned)?.add_to(&mut patch)?;
        }

        let t = K8sTimer::new("deployments", "patch");
        let result = api
            .patch(&name, &PatchParams::default(), &Patch::Strategic(&patch))
            .await;
        t.finish(result.is_ok());
        match result {
            Ok(written) => {
                let text = match update {
                    Update::McpK8s(_) => summary(&written)?,
                    Update::ServiceAccount { .. } => {
                        format!("Deployment {name} updated in namespace {ns}")
                    }
                };
                let events = plugins.events();
                plugins.written(state, &ns, &written);
                return Ok(with_plugin_output(text, &events));
            }
            // The Deployment changed since the dry run (often just a
            // controller's status update): start over from its new state.
            Err(kube::Error::Api(status)) if status.code == 409 && attempt < CONFLICT_RETRIES => {
                tokio::time::sleep(Duration::from_millis(100 * u64::from(attempt))).await;
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// mcp-k8s's `update_deployment`, its write held back: the result of its dry
/// run, which its guardrails checked, and the patch it would have sent.
async fn mcp_k8s_update(
    state: &AppState,
    perms: &ActionPermissions,
    args: &Value,
) -> Result<(Deployment, Value), String> {
    let held = hold_write(state, perms, "update_deployment", args).await?;
    let (Some(dry_run), true) = (
        held.dry_run.as_ref(),
        held.method == Method::PATCH && held.content_type.as_deref() == Some(STRATEGIC_MERGE_PATCH),
    ) else {
        return Err(held.unexpected("update_deployment"));
    };
    Ok((
        parse(dry_run, "the dry run's Deployment")?,
        parse(&held.body, "the patch")?,
    ))
}

/// The ServiceAccount-only update deckwatch makes itself, as a dry run, and
/// the patch, conditional on the dry run's resourceVersion.
async fn service_account_update(
    state: &AppState,
    ns: &str,
    name: &str,
    service_account: &str,
) -> Result<(Deployment, Value), String> {
    let api = state.deployments_api(ns).map_err(|e| e.to_string())?;
    let mut patch = serde_json::json!({
        "spec": { "template": { "spec": { "serviceAccountName": service_account } } }
    });
    let dry_run = PatchParams {
        dry_run: true,
        ..PatchParams::default()
    };
    let preview = api
        .patch(name, &dry_run, &Patch::Strategic(&patch))
        .await
        .map_err(|e| e.to_string())?;
    if let Some(rv) = &preview.metadata.resource_version {
        patch["metadata"] = serde_json::json!({ "resourceVersion": rv });
    }
    Ok((preview, patch))
}

/// mcp-k8s's secure defaults leave the ServiceAccount token out
/// (`automountServiceAccountToken: false`) when the call names no
/// ServiceAccount, and mount it when the call names one. When a plugin binds
/// the pods to one, mount its token, as the REST API does, unless the call
/// set `automount_service_account_token` itself.
fn mount_plugin_account_token(args: &Value, built: &Deployment, deployment: &mut Deployment) {
    let schema = mcp_k8s::resources::deployment::tool_definitions()
        .into_iter()
        .find(|t| t["name"] == "create_deployment")
        .map(|t| t["inputSchema"].clone())
        .unwrap_or_default();
    let set_by_call = mcp_k8s::resources::podspec::normalize_args(args, &schema)
        .map_or(true, |args| {
            args.get("automount_service_account_token").is_some()
        });
    let Some(before) = pod_spec(built) else {
        return;
    };
    let defaulted = before.service_account_name.is_none()
        && before.automount_service_account_token == Some(false);
    if let Some(after) = deployment
        .spec
        .as_mut()
        .and_then(|s| s.template.spec.as_mut())
    {
        if defaulted && !set_by_call && after.service_account_name.is_some() {
            after.automount_service_account_token = None;
        }
    }
}

fn parse<T: serde::de::DeserializeOwned>(bytes: &[u8], what: &str) -> Result<T, String> {
    serde_json::from_slice(bytes).map_err(|e| format!("can't read {what} from mcp-k8s: {e}"))
}

/// The plugins' result passes the workload guardrails too, as every object
/// mcp-k8s's typed tools write does. With deckwatch's guardrail settings it
/// always does (the plugin step adds containers without a securityContext,
/// no host ports, and only emptyDir, Secret and ConfigMap volumes); this
/// keeps it so if either changes.
fn check_plugin_result(policy: &WorkloadPolicy, deployment: &Deployment) -> Result<(), String> {
    let object = serde_json::to_value(deployment).map_err(|e| e.to_string())?;
    let violations = mcp_k8s::policy::check_object(policy, &object, Source::Typed);
    mcp_k8s::policy::into_result(violations).map_err(|e| {
        format!("The plugins' changes to this Deployment break the guardrails, so it wasn't written. {e}")
    })
}

/// The summary mcp-k8s's Deployment tools return.
fn summary(deployment: &Deployment) -> Result<String, String> {
    let spec = deployment.spec.as_ref();
    let status = deployment.status.as_ref();
    let image = spec
        .and_then(|s| s.template.spec.as_ref())
        .and_then(|s| s.containers.first())
        .and_then(|c| c.image.clone())
        .unwrap_or_default();
    let summary = serde_json::json!({
        "name": deployment.metadata.name.clone().unwrap_or_default(),
        "namespace": deployment.metadata.namespace.clone().unwrap_or_default(),
        "image": image,
        "replicas": {
            "desired": spec.and_then(|s| s.replicas).unwrap_or(1),
            "ready": status.and_then(|s| s.ready_replicas).unwrap_or(0),
            "available": status.and_then(|s| s.available_replicas).unwrap_or(0),
            "updated": status.and_then(|s| s.updated_replicas).unwrap_or(0),
        },
        "created_at": deployment.metadata.creation_timestamp.as_ref().map(|t| t.0.to_string()),
        "labels": deployment.metadata.labels.clone().unwrap_or_default(),
    });
    serde_json::to_string_pretty(&summary).map_err(|e| e.to_string())
}

// ── Holding mcp-k8s's write ──────────────────────────────────────────────────

/// The write an mcp-k8s tool made, held back.
struct HeldWrite {
    method: Method,
    content_type: Option<String>,
    /// The Deployment for a create; the patch for an update.
    body: Bytes,
    /// The result of the last server-side dry run before the write: what the
    /// write would produce, as mcp-k8s checked it.
    dry_run: Option<Bytes>,
}

impl HeldWrite {
    fn unexpected(&self, tool: &str) -> String {
        format!(
            "mcp-k8s's {tool} wrote in a way deckwatch can't add plugins to ({} {}{}); \
             nothing was written",
            self.method,
            self.content_type.as_deref().unwrap_or("no content type"),
            if self.dry_run.is_some() {
                ""
            } else {
                ", without a dry run"
            },
        )
    }
}

/// What [`hold_write`]'s stand-in API client saw.
#[derive(Default)]
struct Seen {
    dry_run: Option<Bytes>,
    write: Option<HeldWrite>,
    /// The first write that wasn't the Deployment's, or a second one: it was
    /// refused, not sent.
    refused: Option<String>,
}

/// Run mcp-k8s's typed tool `tool` with its write held back. Its client
/// sends reads and server-side dry runs to the API server, and keeps the
/// Deployment write instead, answering it as the API server would have: with
/// the last dry run's result, or the posted object. So the tool builds the
/// object or patch, validates it and runs its guardrails as always, and its
/// refusals and API errors come back unchanged. Any other write, or a second
/// one, is refused and fails the call: nothing the tool writes reaches the
/// API server.
async fn hold_write(
    state: &AppState,
    perms: &ActionPermissions,
    tool: &str,
    args: &Value,
) -> Result<HeldWrite, String> {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let api_server = state.kube_client.clone();
    let recorder = seen.clone();
    let service = tower::service_fn(move |request: Request<Body>| {
        let (seen, api_server) = (recorder.clone(), api_server.clone());
        async move {
            let dry_run = request
                .uri()
                .query()
                .is_some_and(|q| q.split('&').any(|pair| pair == "dryRun=All"));
            let reads = matches!(*request.method(), Method::GET | Method::HEAD);
            if !reads && !dry_run {
                return hold(&seen, request).await;
            }
            let response = api_server.send(request).await?;
            if !dry_run || !response.status().is_success() {
                return Ok(response);
            }
            let (parts, body) = response.into_parts();
            let bytes = body.collect_bytes().await?;
            lock(&seen).dry_run = Some(bytes.clone());
            Ok::<_, kube::Error>(Response::from_parts(parts, Body::from(bytes)))
        }
    });
    let client = mcp_k8s::K8sClient::new(
        kube::Client::new(service, state.kube_client.default_namespace()),
        state.allowed_namespaces.clone(),
        perms.clone(),
    );
    let result = mcp_k8s::resources::deployment::handle_tool(&client, tool, args)
        .await
        .unwrap_or_else(|| Err(format!("unknown tool: {tool}")));

    let seen = std::mem::take(&mut *lock(&seen));
    if let Some(request) = seen.refused {
        return Err(format!(
            "mcp-k8s's {tool} made a write deckwatch doesn't expect ({request}), so it can't \
             add plugins to it; nothing was written"
        ));
    }
    result?;
    seen.write
        .ok_or_else(|| format!("mcp-k8s's {tool} wrote nothing"))
}

/// Whether `path` is a namespace's Deployments, or one Deployment.
fn is_deployment_path(path: &str) -> bool {
    matches!(
        path.trim_matches('/').split('/').collect::<Vec<_>>()[..],
        ["apis", "apps", "v1", "namespaces", _, "deployments"]
            | ["apis", "apps", "v1", "namespaces", _, "deployments", _]
    )
}

fn lock(seen: &Mutex<Seen>) -> std::sync::MutexGuard<'_, Seen> {
    seen.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keep the Deployment write instead of sending it, and answer it as the API
/// server would. Refuse any other.
async fn hold(seen: &Mutex<Seen>, request: Request<Body>) -> Result<Response<Body>, kube::Error> {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let body = request.into_body().collect_bytes().await?;
    let mut seen = lock(seen);
    if seen.write.is_some() || !is_deployment_path(&path) {
        seen.refused
            .get_or_insert_with(|| format!("{method} {path}"));
        let status = serde_json::json!({
            "kind": "Status", "apiVersion": "v1", "metadata": {}, "status": "Failure",
            "reason": "InternalError", "code": 500,
            "message": "deckwatch holds back an mcp-k8s tool's Deployment write and refuses any other",
        });
        return Ok(json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            status.to_string().into_bytes(),
        ));
    }
    let answer = match (&method, &seen.dry_run) {
        (&Method::POST, _) | (_, None) => body.clone(),
        (_, Some(result)) => result.clone(),
    };
    let status = if method == Method::POST {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    seen.write = Some(HeldWrite {
        method,
        content_type,
        body,
        dry_run: seen.dry_run.clone(),
    });
    Ok(json_response(status, answer))
}

fn json_response(status: StatusCode, body: impl Into<Body>) -> Response<Body> {
    let mut response = Response::new(body.into());
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    response
}

// ── The plugins' changes as a patch ──────────────────────────────────────────

/// What the plugin step changed on a Deployment. It only adds: annotations
/// on the Deployment, env vars and volume mounts at the end of the first
/// container's, containers, init containers and volumes at the end of the
/// pod's, and a ServiceAccount where the pod had none.
#[derive(Debug, Default)]
struct PluginChanges {
    annotations: BTreeMap<String, String>,
    service_account_name: Option<String>,
    first_container: String,
    env: Vec<EnvVar>,
    volume_mounts: Vec<VolumeMount>,
    containers: Vec<Container>,
    init_containers: Vec<Container>,
    volumes: Vec<Volume>,
}

impl PluginChanges {
    /// The changes from `before` to `after`, the plugin step's input and
    /// output. An error if they aren't all additions of the kinds above,
    /// which a strategic merge patch reproduces.
    fn between(before: &Deployment, after: &Deployment) -> Result<Self, String> {
        let added = |key: &String, value: &String| {
            before
                .metadata
                .annotations
                .as_ref()
                .and_then(|a| a.get(key))
                != Some(value)
        };
        let mut changes = PluginChanges {
            annotations: after
                .metadata
                .annotations
                .iter()
                .flatten()
                .filter(|(k, v)| added(k, v))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            ..Default::default()
        };
        if let (Some(old), Some(new)) = (pod_spec(before), pod_spec(after)) {
            if new.service_account_name != old.service_account_name {
                changes
                    .service_account_name
                    .clone_from(&new.service_account_name);
            }
            if let (Some(old_first), Some(new_first)) =
                (old.containers.first(), new.containers.first())
            {
                changes.first_container.clone_from(&new_first.name);
                changes.env = appended(old_first.env.as_deref(), new_first.env.as_deref());
                changes.volume_mounts = appended(
                    old_first.volume_mounts.as_deref(),
                    new_first.volume_mounts.as_deref(),
                );
                // A patch merges volume mounts by path, so a second mount at a
                // path would replace the first instead of being refused.
                let mut paths: Vec<&str> = new_first
                    .volume_mounts
                    .iter()
                    .flatten()
                    .map(|m| m.mount_path.as_str())
                    .collect();
                paths.sort_unstable();
                if paths.windows(2).any(|w| w[0] == w[1]) {
                    return Err(format!(
                        "the plugins mount two volumes at the same path in container {}, so \
                         this Deployment wasn't written",
                        new_first.name
                    ));
                }
            }
            changes.containers = appended(Some(&old.containers[..]), Some(&new.containers[..]));
            changes.init_containers = appended(
                old.init_containers.as_deref(),
                new.init_containers.as_deref(),
            );
            changes.volumes = appended(old.volumes.as_deref(), new.volumes.as_deref());
        }
        let mut replayed = before.clone();
        changes.apply(&mut replayed);
        if replayed != *after {
            return Err(
                "the plugins changed this Deployment in a way deckwatch can't send as a patch, \
                 so it wasn't written"
                    .to_string(),
            );
        }
        Ok(changes)
    }

    /// Make the changes to `deployment`, as the plugin step made them.
    fn apply(&self, deployment: &mut Deployment) {
        if !self.annotations.is_empty() {
            deployment
                .metadata
                .annotations
                .get_or_insert_with(BTreeMap::new)
                .extend(self.annotations.clone());
        }
        let Some(pod) = deployment
            .spec
            .as_mut()
            .and_then(|s| s.template.spec.as_mut())
        else {
            return;
        };
        if self.service_account_name.is_some() {
            pod.service_account_name
                .clone_from(&self.service_account_name);
        }
        if let Some(first) = pod.containers.first_mut() {
            extend(&mut first.env, &self.env);
            extend(&mut first.volume_mounts, &self.volume_mounts);
        }
        pod.containers.extend(self.containers.iter().cloned());
        extend(&mut pod.init_containers, &self.init_containers);
        extend(&mut pod.volumes, &self.volumes);
    }

    /// Add the changes to the strategic merge patch `patch`. Lists merge by
    /// name (volume mounts by mount path), so additions to the first
    /// container go into the patch's entry for it, created if it has none.
    fn add_to(&self, patch: &mut Value) -> Result<(), String> {
        if !self.annotations.is_empty() {
            let annotations = object_at(patch, &["metadata", "annotations"])?;
            for (key, value) in &self.annotations {
                annotations.insert(key.clone(), Value::String(value.clone()));
            }
        }
        let pod_changes = self.service_account_name.is_some()
            || !self.env.is_empty()
            || !self.volume_mounts.is_empty()
            || !self.containers.is_empty()
            || !self.init_containers.is_empty()
            || !self.volumes.is_empty();
        if !pod_changes {
            return Ok(());
        }
        let pod = object_at(patch, &["spec", "template", "spec"])?;
        if let Some(sa) = &self.service_account_name {
            pod.insert("serviceAccountName".into(), Value::String(sa.clone()));
        }
        if !self.env.is_empty() || !self.volume_mounts.is_empty() {
            let containers = array_at(pod, "containers")?;
            let at = match containers
                .iter()
                .position(|c| c["name"].as_str() == Some(self.first_container.as_str()))
            {
                Some(at) => at,
                None => {
                    containers.push(serde_json::json!({ "name": self.first_container }));
                    containers.len() - 1
                }
            };
            let entry = containers[at]
                .as_object_mut()
                .ok_or("the patch's containers aren't objects")?;
            append(entry, "env", &self.env)?;
            append(entry, "volumeMounts", &self.volume_mounts)?;
        }
        append(pod, "containers", &self.containers)?;
        append(pod, "initContainers", &self.init_containers)?;
        append(pod, "volumes", &self.volumes)
    }
}

fn pod_spec(deployment: &Deployment) -> Option<&PodSpec> {
    deployment.spec.as_ref()?.template.spec.as_ref()
}

/// The items `after` has past the length of `before`.
fn appended<T: Clone>(before: Option<&[T]>, after: Option<&[T]>) -> Vec<T> {
    let skip = before.map_or(0, <[T]>::len);
    after
        .and_then(|a| a.get(skip..))
        .map(<[T]>::to_vec)
        .unwrap_or_default()
}

/// Append `items` to `list`, creating it if they aren't none.
fn extend<T: Clone>(list: &mut Option<Vec<T>>, items: &[T]) {
    if !items.is_empty() {
        list.get_or_insert_with(Vec::new).extend_from_slice(items);
    }
}

/// Append `items` to the list under `key` in `object`, creating it if they
/// aren't none. A strategic merge patch merges the list by key, so items the
/// object doesn't have yet are added at the end of the object's list.
fn append<T: serde::Serialize>(
    object: &mut Map<String, Value>,
    key: &str,
    items: &[T],
) -> Result<(), String> {
    if items.is_empty() {
        return Ok(());
    }
    let list = array_at(object, key)?;
    for item in items {
        list.push(serde_json::to_value(item).map_err(|e| e.to_string())?);
    }
    Ok(())
}

/// The object at `path` in `value`, created where missing.
fn object_at<'a>(
    value: &'a mut Value,
    path: &[&str],
) -> Result<&'a mut Map<String, Value>, String> {
    let not_an_object =
        |depth: usize| format!("the patch's {} isn't an object", path[..depth].join("."));
    let mut at = value;
    for (depth, key) in path.iter().enumerate() {
        if at.is_null() {
            *at = Value::Object(Map::new());
        }
        let Some(object) = at.as_object_mut() else {
            return Err(not_an_object(depth));
        };
        at = object.entry(*key).or_insert(Value::Null);
    }
    if at.is_null() {
        *at = Value::Object(Map::new());
    }
    at.as_object_mut().ok_or_else(|| not_an_object(path.len()))
}

/// The array under `key` in `object`, created if missing.
fn array_at<'a>(
    object: &'a mut Map<String, Value>,
    key: &str,
) -> Result<&'a mut Vec<Value>, String> {
    let slot = object.entry(key).or_insert(Value::Null);
    if slot.is_null() {
        *slot = Value::Array(Vec::new());
    }
    slot.as_array_mut()
        .ok_or_else(|| format!("the patch's {key} isn't a list"))
}

#[cfg(test)]
#[path = "mcp_deployments_tests.rs"]
mod tests;
