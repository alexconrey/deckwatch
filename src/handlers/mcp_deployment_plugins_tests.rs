//! MCP `create_deployment`, `update_deployment` and `create_application`
//! run the same plugin step as the REST API (#283): the same changes to the
//! Deployment, Kubernetes objects, ServiceAccounts, status and events, in one
//! write, behind mcp-k8s's guardrails. With no plugin loaded, MCP writes are
//! mcp-k8s's, unchanged.
//!
//! The Deployment's own annotations, which opt it in to plugins, take
//! effect in the write that sets them, through the REST API and MCP alike,
//! and neither lets them change deckwatch's bookkeeping annotations.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::*;
use crate::handlers::{applications, deployments, mcp_guardrails::McpGuardrails};
use crate::plugin_fixture::capture::capture_async;
use crate::plugin_fixture::fake_kube::{status, FakeKube, Recorded};
use crate::plugin_fixture::{test_state, Behavior, FixturePlugin, LogLevel};
use crate::plugins::LoadedPlugin;

// ---------------------------------------------------------------------------
// A cluster
// ---------------------------------------------------------------------------

const DEPLOYMENTS: &str = "/apis/apps/v1/namespaces/shop/deployments";
const WEB: &str = "/apis/apps/v1/namespaces/shop/deployments/web";

/// The `shop` namespace, with room for one Deployment, `web`: create, get,
/// list, replace, and strategic merge patches with server-side dry runs and
/// resourceVersion preconditions; the pod, ingress and CronJob lists the REST
/// handlers make; and what plugins ask for (ConfigMaps by server-side apply,
/// ServiceAccounts) and Events. Every request is recorded.
#[derive(Clone, Default)]
struct Cluster {
    deployment: Arc<Mutex<Option<Value>>>,
    /// Dry runs after which the Deployment changes, as a controller's status
    /// update changes it, before the write that follows.
    changes_after_dry_run: Arc<AtomicU32>,
}

impl Cluster {
    fn with(deployment: Value) -> Self {
        let cluster = Self::default();
        *cluster.deployment.lock().unwrap() = Some(deployment);
        cluster
    }

    fn kube(&self) -> FakeKube {
        let cluster = self.clone();
        FakeKube::with_query(move |method, path, query, body| {
            cluster.handle(method, path, query, body)
        })
    }

    fn stored(&self) -> Value {
        self.deployment
            .lock()
            .unwrap()
            .clone()
            .expect("a Deployment")
    }

    fn handle(&self, method: &str, path: &str, query: &str, body: &Value) -> Option<(u16, Value)> {
        let dry_run = query.split('&').any(|pair| pair == "dryRun=All");
        let list = |kind: &str, items: Vec<Value>| json!({ "apiVersion": "v1", "kind": kind, "metadata": {}, "items": items });
        let mut stored = self.deployment.lock().unwrap();
        match (method, path) {
            ("POST", DEPLOYMENTS) => {
                if stored.is_some() {
                    return Some(status(409, "AlreadyExists"));
                }
                let mut created = body.clone();
                created["metadata"]["uid"] = json!("uid-web");
                created["metadata"]["resourceVersion"] = json!("1");
                created["metadata"]["creationTimestamp"] = json!("2026-12-01T10:00:00Z");
                *stored = Some(created.clone());
                Some((201, created))
            }
            ("GET", DEPLOYMENTS) => Some((
                200,
                list("DeploymentList", stored.iter().cloned().collect()),
            )),
            ("GET", WEB) => Some(stored.clone().map_or(status(404, "NotFound"), |d| (200, d))),
            ("PUT", WEB) => {
                let current = stored.clone()?;
                if body["metadata"]["resourceVersion"] != current["metadata"]["resourceVersion"] {
                    return Some(status(409, "Conflict"));
                }
                let mut replaced = body.clone();
                replaced["metadata"]["resourceVersion"] = next_version(&current);
                *stored = Some(replaced.clone());
                Some((200, replaced))
            }
            ("PATCH", WEB) => {
                let current = stored.clone()?;
                let mut patch = body.clone();
                let precondition = patch
                    .get_mut("metadata")
                    .and_then(Value::as_object_mut)
                    .and_then(|m| m.remove("resourceVersion"));
                if precondition.is_some_and(|rv| rv != current["metadata"]["resourceVersion"]) {
                    return Some(status(409, "Conflict"));
                }
                let mut patched = current.clone();
                strategic_merge(&mut patched, &patch);
                if dry_run {
                    let pending = self.changes_after_dry_run.load(Ordering::SeqCst);
                    if pending > 0 {
                        self.changes_after_dry_run
                            .store(pending - 1, Ordering::SeqCst);
                        let mut changed = current;
                        changed["metadata"]["resourceVersion"] = next_version(&changed);
                        *stored = Some(changed);
                    }
                } else {
                    patched["metadata"]["resourceVersion"] = next_version(&current);
                    *stored = Some(patched.clone());
                }
                Some((200, patched))
            }
            ("GET", "/api/v1/namespaces/shop/pods") => Some((200, list("PodList", vec![]))),
            ("GET", "/apis/networking.k8s.io/v1/namespaces/shop/ingresses") => {
                Some((200, list("IngressList", vec![])))
            }
            ("GET", "/apis/batch/v1/namespaces/shop/cronjobs") => {
                Some((200, list("CronJobList", vec![])))
            }
            ("GET", "/api/v1") => Some((
                200,
                json!({
                    "kind": "APIResourceList", "apiVersion": "v1", "groupVersion": "v1",
                    "resources": [{
                        "name": "configmaps", "singularName": "configmap", "namespaced": true,
                        "kind": "ConfigMap", "verbs": ["create", "get", "patch"],
                    }],
                }),
            )),
            ("PATCH", "/api/v1/namespaces/shop/configmaps/from-plugin") => {
                Some((200, body.clone()))
            }
            ("POST", "/api/v1/namespaces/shop/serviceaccounts") => Some((201, body.clone())),
            ("POST", "/apis/events.k8s.io/v1/namespaces/shop/events") => Some((201, body.clone())),
            _ => None,
        }
    }
}

fn next_version(deployment: &Value) -> Value {
    let rv: u64 = deployment["metadata"]["resourceVersion"]
        .as_str()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    json!((rv + 1).to_string())
}

/// A strategic merge patch, as the API server applies the ones these tests
/// send: maps merge, `null` deletes, the lists of containers, init
/// containers, volumes and env vars merge by `name` and volume mounts by
/// `mountPath`, and other lists are replaced.
fn strategic_merge(target: &mut Value, patch: &Value) {
    let Value::Object(patch) = patch else {
        *target = patch.clone();
        return;
    };
    if !target.is_object() {
        *target = json!({});
    }
    let target = target.as_object_mut().unwrap();
    for (key, value) in patch {
        if value.is_null() {
            target.remove(key);
            continue;
        }
        let merge_key = match key.as_str() {
            "containers" | "initContainers" | "volumes" | "env" => Some("name"),
            "volumeMounts" => Some("mountPath"),
            _ => None,
        };
        let merged = match (target.get_mut(key), merge_key, value) {
            (Some(Value::Array(items)), Some(merge_key), Value::Array(patch_items)) => {
                for item in patch_items {
                    match items.iter_mut().find(|i| i[merge_key] == item[merge_key]) {
                        Some(existing) => strategic_merge(existing, item),
                        None => items.push(item.clone()),
                    }
                }
                true
            }
            (Some(existing), _, Value::Object(_)) if existing.is_object() => {
                strategic_merge(existing, value);
                true
            }
            _ => false,
        };
        if !merged {
            target.insert(key.clone(), value.clone());
        }
    }
}

/// `web` in `shop`, part of application `shop`, as an earlier save left it.
fn web() -> Value {
    json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {
            "name": "web", "namespace": "shop", "uid": "uid-web", "resourceVersion": "1",
            "labels": { "app": "web", "deckwatch.io/application": "shop" },
        },
        "spec": {
            "replicas": 1,
            "selector": { "matchLabels": { "app": "web" } },
            "template": {
                "metadata": { "labels": { "app": "web" } },
                "spec": { "containers": [{ "name": "web", "image": "nginx:1.27" }] },
            },
        },
    })
}

// ---------------------------------------------------------------------------
// The plugin, and what it does to a Deployment
// ---------------------------------------------------------------------------

/// The fixture plugin's `apply()`: one of everything a plugin can ask of a
/// Deployment, and a warning.
const EVERYTHING: &str = r#"{
  "env_vars": [{ "name": "FROM_PLUGIN", "value": "1" }],
  "sidecars": [{
    "name": "agent",
    "image": "registry.example.com/agent:1",
    "volumes": [{ "name": "shared", "volume_type": "emptyDir" }],
    "volume_mounts": [{ "name": "shared", "mount_path": "/shared" }],
    "primary_volume_mounts": [{ "name": "shared", "mount_path": "/shared", "read_only": true }]
  }],
  "init_containers": [{ "name": "setup", "image": "registry.example.com/setup:1" }],
  "wants_service_account": {
    "name": "web-identity",
    "irsa_role_arn": "arn:aws:iam::123456789012:role/web"
  },
  "kubernetes_resources": [{
    "apiVersion": "v1",
    "kind": "ConfigMap",
    "metadata": { "name": "from-plugin", "namespace": "shop" },
    "data": { "k": "v" }
  }],
  "warnings": ["sidecar image is not pinned"]
}"#;

/// The plugin's log line, which shows its `apply()` ran.
const APPLY_RAN: &str = "vault apply ran";

fn vault() -> LoadedPlugin {
    plugin(EVERYTHING)
}

fn plugin(output: &str) -> LoadedPlugin {
    FixturePlugin::new()
        .export(
            "apply",
            Behavior::logs_then_output(&[(LogLevel::Info, APPLY_RAN)], output),
        )
        .loaded("vault")
}

/// What the plugin step put into a Deployment: the annotations recording
/// it, the first container's env var and volume mount, the containers after
/// the first, the init containers, the volumes and the ServiceAccount.
fn plugin_effects(deployment: &Value) -> Value {
    let pod = &deployment["spec"]["template"]["spec"];
    let annotations: Map<String, Value> = deployment["metadata"]["annotations"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| k.starts_with("deckwatch.plugin"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let env: Vec<&Value> = pod["containers"][0]["env"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["name"] == "FROM_PLUGIN")
        .collect();
    let containers = pod["containers"].as_array().cloned().unwrap_or_default();
    json!({
        "annotations": annotations,
        "env": env,
        "volume_mounts": pod["containers"][0]["volumeMounts"],
        "sidecars": containers.get(1..).unwrap_or_default(),
        "init_containers": pod["initContainers"],
        "volumes": pod["volumes"],
        "service_account": pod["serviceAccountName"],
    })
}

/// [`plugin_effects`] of a Deployment the fixture plugin changed.
fn expected_effects() -> Value {
    json!({
        "annotations": {
            "deckwatch.plugin-env/vault": "FROM_PLUGIN",
            "deckwatch.plugin-sidecar/vault": "agent",
            "deckwatch.plugin-sa/vault": "web-identity",
        },
        "env": [{ "name": "FROM_PLUGIN", "value": "1" }],
        "volume_mounts": [{ "name": "shared", "mountPath": "/shared", "readOnly": true }],
        "sidecars": [{
            "name": "agent",
            "image": "registry.example.com/agent:1",
            "volumeMounts": [{ "name": "shared", "mountPath": "/shared" }],
        }],
        "init_containers": [{ "name": "setup", "image": "registry.example.com/setup:1" }],
        "volumes": [{ "name": "shared", "emptyDir": {} }],
        "service_account": "web-identity",
    })
}

/// The plugin's follow-ups once the Deployment is written, in order: its
/// ServiceAccount, then the ConfigMap it returned (discovery, then
/// server-side apply). They run in the background.
async fn followups(fake: &FakeKube) -> Vec<(String, String, Value)> {
    let followup = |r: &Recorded| {
        r.path == "/api/v1"
            || r.path.contains("/configmaps/")
            || r.path.ends_with("/serviceaccounts")
    };
    for _ in 0..500 {
        let requests: Vec<Recorded> = fake.requests().into_iter().filter(followup).collect();
        let done = |end: &str| requests.iter().any(|r| r.path.ends_with(end));
        if done("/serviceaccounts") && done("/configmaps/from-plugin") {
            return requests
                .into_iter()
                .map(|r| (r.method, r.path, r.body))
                .collect();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "the plugin's follow-ups never finished: {:#?}",
        fake.requests()
    );
}

fn assert_followups(followups: &[(String, String, Value)]) {
    let paths: Vec<(&str, &str)> = followups
        .iter()
        .map(|(m, p, _)| (m.as_str(), p.as_str()))
        .collect();
    assert_eq!(
        paths,
        [
            ("POST", "/api/v1/namespaces/shop/serviceaccounts"),
            ("GET", "/api/v1"),
            ("PATCH", "/api/v1/namespaces/shop/configmaps/from-plugin"),
        ]
    );
    let sa = &followups[0].2;
    assert_eq!(sa["metadata"]["name"], "web-identity");
    assert_eq!(
        sa["metadata"]["annotations"]["eks.amazonaws.com/role-arn"],
        "arn:aws:iam::123456789012:role/web"
    );
    assert_eq!(followups[2].2["data"]["k"], "v");
}

/// The plugin status rows: (application, plugin, health, event codes).
async fn status_rows(state: &AppState) -> Vec<(String, String, String, Vec<String>)> {
    state.plugin_telemetry.flush().await;
    crate::entities::plugin_status::Entity::find()
        .all(&state.db)
        .await
        .unwrap()
        .into_iter()
        .map(|row| {
            let events: Vec<Value> = serde_json::from_str(&row.last_events).unwrap();
            let codes = events
                .iter()
                .map(|e| e["code"].as_str().unwrap_or_default().to_string())
                .collect();
            (row.application_id, row.plugin_name, row.health, codes)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Calls
// ---------------------------------------------------------------------------

async fn call(state: &AppState, tool: &str, args: Value) -> Result<String, String> {
    let req = JsonRpcRequest {
        jsonrpc: "2.0".into(),
        id: Some(json!(1)),
        method: "tools/call".into(),
        params: json!({ "name": tool, "arguments": args }),
    };
    let resp = handle_tool_call(state, &req).await;
    match (resp.result, resp.error) {
        (Some(result), _) => Ok(result["content"][0]["text"]
            .as_str()
            .expect("text content")
            .to_string()),
        (None, Some(error)) => Err(error.message),
        (None, None) => panic!("empty JSON-RPC response"),
    }
}

/// A tool result: its JSON, and the fenced plugin events after it.
fn split(text: &str) -> (Value, String) {
    let (json, events) = match text.split_once("\n\nPlugin events (") {
        Some((json, rest)) => (json, rest.to_string()),
        None => (text, String::new()),
    };
    (serde_json::from_str(json).expect("JSON part"), events)
}

fn assert_warning_fenced(events: &str) {
    assert!(events.starts_with("1):"), "{events}");
    let begin = events.find("----- BEGIN UNTRUSTED PLUGIN OUTPUT ").unwrap();
    let end = events.find("----- END UNTRUSTED PLUGIN OUTPUT ").unwrap();
    let at = events.find("sidecar image is not pinned").unwrap();
    assert!(begin < at && at < end, "{events}");
    assert!(events.contains("vault (apply)"), "{events}");
}

/// The Deployment in a request mcp-k8s or deckwatch sent.
fn sent(fake: &FakeKube, method: &str, path: &str, dry_run: bool) -> Vec<Value> {
    fake.requests()
        .into_iter()
        .filter(|r| r.method == method && r.path == path && r.query.contains("dryRun") == dry_run)
        .map(|r| r.body)
        .collect()
}

fn deployment_requests(fake: &FakeKube) -> Vec<Recorded> {
    fake.requests()
        .into_iter()
        .filter(|r| r.path.starts_with(DEPLOYMENTS))
        .collect()
}

/// mcp-k8s's own tool, called directly with deckwatch's default guardrails.
async fn mcp_k8s_alone(kube: kube::Client, tool: &str, args: &Value) -> Result<String, String> {
    let client = mcp_k8s::K8sClient::new(kube, vec![], McpGuardrails::default().permissions());
    mcp_k8s::mcp::handle_tool(&client, tool, args)
        .await
        .expect("an mcp-k8s tool")
}

fn create_args() -> Value {
    json!({
        "namespace": "shop",
        "name": "web",
        "image": "nginx:1.27",
        "labels": { "deckwatch.io/application": "shop" },
    })
}

fn update_args() -> Value {
    json!({ "namespace": "shop", "name": "web", "image": "nginx:1.28" })
}

// ---------------------------------------------------------------------------
// The same plugin effects as REST
// ---------------------------------------------------------------------------

#[tokio::test]
async fn create_deployment_runs_the_plugins_as_rest_create_does() {
    // REST.
    let rest = Cluster::default();
    let rest_kube = rest.kube();
    let dir = tempfile::tempdir().unwrap();
    let rest_state = test_state(dir.path(), vec![vault()], Some(rest_kube.client())).await;
    crate::plugin_status::spawn_worker(&rest_state);
    let req: deployments::CreateDeploymentRequest = serde_json::from_value(json!({
        "name": "web",
        "image": "nginx:1.27",
        "labels": { "deckwatch.io/application": "shop" },
    }))
    .unwrap();
    let (_, Json(response)) = deployments::create(
        State(rest_state.clone()),
        axum::extract::Path("shop".into()),
        Json(req),
    )
    .await
    .unwrap();
    assert_eq!(response.plugin_events.len(), 1);
    assert_eq!(
        response.plugin_events[0].event.message,
        "sidecar image is not pinned"
    );

    // MCP.
    let mcp = Cluster::default();
    let mcp_kube = mcp.kube();
    let dir = tempfile::tempdir().unwrap();
    let mcp_state = test_state(dir.path(), vec![vault()], Some(mcp_kube.client())).await;
    crate::plugin_status::spawn_worker(&mcp_state);
    let text = call(&mcp_state, "create_deployment", create_args())
        .await
        .unwrap();
    let (summary, events) = split(&text);
    assert_eq!(summary["name"], "web");
    assert_eq!(summary["image"], "nginx:1.27");
    assert_warning_fenced(&events);

    // One create each, with the same changes from the plugin.
    for fake in [&rest_kube, &mcp_kube] {
        assert_eq!(sent(fake, "POST", DEPLOYMENTS, false).len(), 1);
    }
    assert_eq!(plugin_effects(&rest.stored()), expected_effects());
    assert_eq!(plugin_effects(&mcp.stored()), expected_effects());
    // The plugin's changes come on top of mcp-k8s's Deployment: its labels
    // and secure defaults are still there.
    let stored = mcp.stored();
    assert_eq!(
        stored["metadata"]["labels"]["app.kubernetes.io/managed-by"],
        "mcp-k8s"
    );
    assert_eq!(
        stored["spec"]["template"]["spec"]["securityContext"]["runAsNonRoot"],
        true
    );

    // The same objects and ServiceAccount afterwards, and the same status.
    let rest_followups = followups(&rest_kube).await;
    assert_followups(&rest_followups);
    assert_eq!(followups(&mcp_kube).await, rest_followups);
    let rest_rows = status_rows(&rest_state).await;
    assert_eq!(
        rest_rows,
        [(
            "shop/shop".to_string(),
            "vault".to_string(),
            "degraded".to_string(),
            vec![crate::plugin_events::codes::UNSPECIFIED.to_string()],
        )]
    );
    assert_eq!(status_rows(&mcp_state).await, rest_rows);
}

/// A 2026-07-28 `tools/call` of `create_deployment` goes through the same
/// dispatch: the plugin's changes are in the one create, and its warning is
/// in an ordinary result (not `isError`), exactly as on 2025-11-25.
#[tokio::test]
async fn a_2026_07_28_create_deployment_runs_the_plugins_too() {
    let cluster = Cluster::default();
    let kube = cluster.kube();
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), vec![vault()], Some(kube.client())).await;
    crate::plugin_status::spawn_worker(&state);
    let mut headers = HeaderMap::new();
    headers.insert("mcp-protocol-version", "2026-07-28".parse().unwrap());
    headers.insert("mcp-method", "tools/call".parse().unwrap());
    headers.insert("mcp-name", "create_deployment".parse().unwrap());
    let request: JsonRpcRequest = serde_json::from_value(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "create_deployment",
            "arguments": create_args(),
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
            },
        },
    }))
    .unwrap();
    let response = handle_mcp(State(state.clone()), headers, Json(request))
        .await
        .into_response();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let result = &body["result"];
    assert_eq!(result["resultType"], "complete", "{body}");
    assert!(result.get("isError").is_none(), "{body}");
    let (summary, events) = split(result["content"][0]["text"].as_str().unwrap());
    assert_eq!(summary["name"], "web");
    assert_warning_fenced(&events);

    assert_eq!(sent(&kube, "POST", DEPLOYMENTS, false).len(), 1);
    assert_eq!(plugin_effects(&cluster.stored()), expected_effects());
}

#[tokio::test]
async fn update_deployment_runs_the_plugins_as_rest_update_does() {
    // REST.
    let rest = Cluster::with(web());
    let rest_kube = rest.kube();
    let dir = tempfile::tempdir().unwrap();
    let rest_state = test_state(dir.path(), vec![vault()], Some(rest_kube.client())).await;
    crate::plugin_status::spawn_worker(&rest_state);
    let req: deployments::UpdateDeploymentRequest =
        serde_json::from_value(json!({ "image": "nginx:1.28" })).unwrap();
    let Json(response) = deployments::update(
        State(rest_state.clone()),
        axum::extract::Path(("shop".into(), "web".into())),
        Json(req),
    )
    .await
    .unwrap();
    assert_eq!(response.plugin_events.len(), 1);

    // MCP.
    let mcp = Cluster::with(web());
    let mcp_kube = mcp.kube();
    let dir = tempfile::tempdir().unwrap();
    let mcp_state = test_state(dir.path(), vec![vault()], Some(mcp_kube.client())).await;
    crate::plugin_status::spawn_worker(&mcp_state);
    let text = call(&mcp_state, "update_deployment", update_args())
        .await
        .unwrap();
    let (summary, events) = split(&text);
    assert_eq!(summary["image"], "nginx:1.28");
    assert_warning_fenced(&events);

    // One write each: the update and the plugin's changes together.
    assert_eq!(sent(&rest_kube, "PUT", WEB, false).len(), 1);
    let writes = sent(&mcp_kube, "PATCH", WEB, false);
    assert_eq!(writes.len(), 1, "{writes:#?}");
    assert_eq!(
        writes[0]["metadata"]["resourceVersion"], "1",
        "a precondition"
    );
    for stored in [rest.stored(), mcp.stored()] {
        assert_eq!(plugin_effects(&stored), expected_effects());
        assert_eq!(
            stored["spec"]["template"]["spec"]["containers"][0]["image"],
            "nginx:1.28"
        );
    }

    let rest_followups = followups(&rest_kube).await;
    assert_followups(&rest_followups);
    assert_eq!(followups(&mcp_kube).await, rest_followups);
    let rest_rows = status_rows(&rest_state).await;
    assert_eq!(rest_rows.len(), 1);
    assert_eq!(status_rows(&mcp_state).await, rest_rows);
}

#[tokio::test]
async fn create_application_runs_the_plugins_on_its_starter_deployment() {
    let request = || json!({ "name": "web", "template_id": "web-app", "create_deployment": true });

    // REST (the web UI's new application).
    let rest = Cluster::default();
    let rest_kube = rest.kube();
    let dir = tempfile::tempdir().unwrap();
    let rest_state = test_state(dir.path(), vec![vault()], Some(rest_kube.client())).await;
    crate::plugin_status::spawn_worker(&rest_state);
    let req: applications::ApplicationRequest = serde_json::from_value(request()).unwrap();
    let (_, Json(created)) = applications::create(
        State(rest_state.clone()),
        axum::extract::Path("shop".into()),
        Json(req),
    )
    .await
    .unwrap();
    assert_eq!(created.application.deployments.len(), 1);
    assert_eq!(created.plugin_events.len(), 1);
    let json = serde_json::to_value(&created).unwrap();
    assert_eq!(json["name"], "web");
    assert_eq!(json["plugin_events"][0]["severity"], "warning");

    // MCP.
    let mcp = Cluster::default();
    let mcp_kube = mcp.kube();
    let dir = tempfile::tempdir().unwrap();
    let mcp_state = test_state(dir.path(), vec![vault()], Some(mcp_kube.client())).await;
    crate::plugin_status::spawn_worker(&mcp_state);
    let mut args = request();
    args["namespace"] = json!("shop");
    let text = call(&mcp_state, "create_application", args).await.unwrap();
    let (detail, events) = split(&text);
    assert_eq!(detail["name"], "web");
    assert!(detail.get("plugin_events").is_none(), "{detail}");
    assert_warning_fenced(&events);

    for stored in [rest.stored(), mcp.stored()] {
        assert_eq!(plugin_effects(&stored), expected_effects());
        assert_eq!(
            stored["metadata"]["labels"]["deckwatch.io/application"],
            "web"
        );
    }
    let rest_followups = followups(&rest_kube).await;
    assert_followups(&rest_followups);
    assert_eq!(followups(&mcp_kube).await, rest_followups);
    let rest_rows = status_rows(&rest_state).await;
    assert_eq!(rest_rows.len(), 1);
    assert_eq!(rest_rows[0].0, "shop/web");
    assert_eq!(status_rows(&mcp_state).await, rest_rows);
}

/// The MCP call is audited as before: one row for the call.
#[tokio::test]
async fn an_mcp_create_with_plugins_is_audited_as_one_call() {
    use crate::entities::audit_log;
    use sea_orm::{EntityTrait, QueryFilter};

    let cluster = Cluster::default();
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), vec![vault()], Some(cluster.kube().client())).await;
    call(&state, "create_deployment", create_args())
        .await
        .unwrap();
    let mut rows = Vec::new();
    for _ in 0..500 {
        rows = audit_log::Entity::find()
            .filter(audit_log::Column::Source.eq(crate::audit::SOURCE_MCP))
            .all(&state.db)
            .await
            .unwrap();
        if !rows.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = &rows[0];
    assert_eq!(row.tool, "create_deployment");
    assert_eq!(row.outcome, "ok");
    assert_eq!(row.resource_type, "deployment");
    assert_eq!(row.resource_name, "web");
    assert_eq!(row.namespace, "shop");
}

// ---------------------------------------------------------------------------
// Unchanged without plugins, and when no plugin acts
// ---------------------------------------------------------------------------

/// With no plugin loaded, MCP writes are mcp-k8s's own, request for
/// request. With a plugin loaded that changes nothing, the Deployment and
/// the patch written are still exactly mcp-k8s's.
#[tokio::test]
async fn without_plugin_changes_mcp_writes_are_mcp_k8s() {
    let inert = || plugin("{}");
    for plugins in [vec![], vec![inert()]] {
        let loaded = !plugins.is_empty();

        // create_deployment
        let alone = Cluster::default();
        let alone_kube = alone.kube();
        let expected = mcp_k8s_alone(alone_kube.client(), "create_deployment", &create_args())
            .await
            .unwrap();
        let cluster = Cluster::default();
        let kube = cluster.kube();
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), plugins.clone(), Some(kube.client())).await;
        let text = call(&state, "create_deployment", create_args())
            .await
            .unwrap();
        assert_eq!(text, expected, "plugins loaded: {loaded}");
        assert_eq!(
            sent(&kube, "POST", DEPLOYMENTS, false),
            sent(&alone_kube, "POST", DEPLOYMENTS, false),
            "plugins loaded: {loaded}"
        );
        assert_eq!(cluster.stored(), alone.stored());

        // update_deployment
        let alone = Cluster::with(web());
        let alone_kube = alone.kube();
        let expected = mcp_k8s_alone(alone_kube.client(), "update_deployment", &update_args())
            .await
            .unwrap();
        let cluster = Cluster::with(web());
        let kube = cluster.kube();
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), plugins, Some(kube.client())).await;
        let text = call(&state, "update_deployment", update_args())
            .await
            .unwrap();
        assert_eq!(text, expected, "plugins loaded: {loaded}");
        let requests = |fake: &FakeKube| {
            deployment_requests(fake)
                .into_iter()
                .map(|r| (r.method, r.query.contains("dryRun"), r.body))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            requests(&kube),
            requests(&alone_kube),
            "plugins loaded: {loaded}"
        );
        assert_eq!(cluster.stored(), alone.stored());
    }
}

// ---------------------------------------------------------------------------
// Guardrails
// ---------------------------------------------------------------------------

/// Whether a plugin's `apply()` ran: its log line is inside a `plugin
/// apply` span.
fn apply_ran(events: &[crate::plugin_fixture::capture::CapturedEvent]) -> bool {
    events
        .iter()
        .any(|e| e.message == APPLY_RAN && e.span("plugin apply").is_some())
}

/// A request the guardrails refuse never reaches a plugin: nothing is
/// written, no object or ServiceAccount is created, no status is recorded.
#[tokio::test]
async fn a_refused_create_runs_no_plugin() {
    let cluster = Cluster::default();
    let kube = cluster.kube();
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), vec![vault()], Some(kube.client())).await;
    crate::plugin_status::spawn_worker(&state);

    let mut args = create_args();
    args["host_network"] = json!(true);
    let (result, logs) = capture_async(call(&state, "create_deployment", args)).await;
    let error = result.unwrap_err();
    assert!(
        error.contains("rejected by the mcp-k8s workload policy"),
        "{error}"
    );
    assert!(error.contains("allow_host_namespaces"), "{error}");
    assert!(!apply_ran(&logs), "the plugin ran");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(kube.requests().is_empty(), "{:#?}", kube.requests());
    assert!(status_rows(&state).await.is_empty());

    // The same call within the guardrails runs it.
    let (result, logs) = capture_async(call(&state, "create_deployment", create_args())).await;
    result.unwrap();
    assert!(apply_ran(&logs), "the plugin didn't run");
}

/// An update to a Deployment that already breaks a guardrail is refused by
/// mcp-k8s's dry run, before any plugin runs.
#[tokio::test]
async fn a_refused_update_runs_no_plugin() {
    let mut privileged = web();
    privileged["spec"]["template"]["spec"]["hostNetwork"] = json!(true);
    let cluster = Cluster::with(privileged.clone());
    let kube = cluster.kube();
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), vec![vault()], Some(kube.client())).await;
    crate::plugin_status::spawn_worker(&state);

    let (result, logs) = capture_async(call(&state, "update_deployment", update_args())).await;
    let error = result.unwrap_err();
    assert!(
        error.contains("rejected by the mcp-k8s workload policy"),
        "{error}"
    );
    assert!(!apply_ran(&logs), "the plugin ran");
    let methods: Vec<(String, bool)> = deployment_requests(&kube)
        .into_iter()
        .map(|r| (r.method, r.query.contains("dryRun")))
        .collect();
    assert_eq!(
        methods,
        [("GET".to_string(), false), ("PATCH".to_string(), true)],
        "only the read and the dry run"
    );
    assert_eq!(cluster.stored(), privileged);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!kube
        .requests()
        .iter()
        .any(|r| r.path.ends_with("/serviceaccounts") || r.path.contains("/configmaps/")));
    assert!(status_rows(&state).await.is_empty());
}

/// What the plugins add is held to the guardrails too. With deckwatch's
/// settings it always passes; a stricter policy (here an image registry
/// allowlist, which mcp-k8s has and deckwatch doesn't expose) shows the
/// check is there.
#[tokio::test]
async fn the_plugins_changes_are_checked_against_the_guardrails() {
    let cluster = Cluster::default();
    let kube = cluster.kube();
    let dir = tempfile::tempdir().unwrap();
    let sidecar = r#"{"sidecars":[{"name":"agent","image":"docker.io/library/busybox:1"}]}"#;
    let state = test_state(dir.path(), vec![plugin(sidecar)], Some(kube.client())).await;
    let mut policy = McpGuardrails::default().workload_policy();
    policy.allowed_registries = vec!["registry.example.com".into()];
    let perms = McpGuardrails::default()
        .permissions()
        .with_workload_policy(policy);

    let mut args = create_args();
    args["image"] = json!("registry.example.com/web:1");
    let error = mcp_deployments::create(&state, &perms, &args)
        .await
        .unwrap_err();
    assert!(
        error.starts_with("The plugins' changes to this Deployment break the guardrails"),
        "{error}"
    );
    assert!(error.contains("docker.io/library/busybox:1"), "{error}");
    assert!(kube.requests().is_empty(), "{:#?}", kube.requests());
}

// ---------------------------------------------------------------------------
// Concurrent changes
// ---------------------------------------------------------------------------

/// The Deployment changed between mcp-k8s's dry run and the write (a status
/// update): the write fails on its precondition, and the update starts over
/// from the new state, plugins included. The changes land once.
#[tokio::test]
async fn an_update_racing_another_change_starts_over() {
    let cluster = Cluster::with(web());
    cluster.changes_after_dry_run.store(1, Ordering::SeqCst);
    let kube = cluster.kube();
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), vec![vault()], Some(kube.client())).await;

    let (result, logs) = capture_async(call(&state, "update_deployment", update_args())).await;
    result.unwrap();
    let writes = sent(&kube, "PATCH", WEB, false);
    assert_eq!(writes.len(), 2, "one refused, one written");
    assert_eq!(writes[0]["metadata"]["resourceVersion"], "1");
    assert_eq!(writes[1]["metadata"]["resourceVersion"], "2");
    assert_eq!(sent(&kube, "PATCH", WEB, true).len(), 2, "a dry run each");
    let runs = logs
        .iter()
        .filter(|e| e.message == APPLY_RAN && e.span("plugin apply").is_some())
        .count();
    assert_eq!(runs, 2, "the plugins ran for each attempt");
    assert_eq!(plugin_effects(&cluster.stored()), expected_effects());
}

// ---------------------------------------------------------------------------
// ServiceAccounts
// ---------------------------------------------------------------------------

/// An update of only the ServiceAccount is deckwatch's own patch, which the
/// guardrails don't check, with or without plugins: whether it's refused
/// doesn't depend on the plugins loaded. With plugins, they run on it too.
#[tokio::test]
async fn a_service_account_update_runs_the_plugins_and_is_checked_as_before() {
    // A Deployment that breaks a guardrail, so a checked update is refused.
    let mut privileged = web();
    privileged["spec"]["template"]["spec"]["hostNetwork"] = json!(true);
    let args = json!({ "namespace": "shop", "name": "web", "service_account": "builder" });

    for plugins in [vec![], vec![vault()]] {
        let loaded = !plugins.is_empty();
        let cluster = Cluster::with(privileged.clone());
        let kube = cluster.kube();
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), plugins, Some(kube.client())).await;
        let text = call(&state, "update_deployment", args.clone())
            .await
            .unwrap_or_else(|e| panic!("plugins loaded: {loaded}: {e}"));
        let (head, events) = text
            .split_once("\n\nPlugin events (")
            .unwrap_or((text.as_str(), ""));
        assert_eq!(head, "Deployment web updated in namespace shop");

        let stored = cluster.stored();
        let pod = &stored["spec"]["template"]["spec"];
        assert_eq!(
            pod["serviceAccountName"], "builder",
            "plugins loaded: {loaded}"
        );
        if loaded {
            // The plugin's own ServiceAccount doesn't replace the one the
            // call set; everything else it asks for is there.
            assert!(events.contains("kept service account builder"), "{events}");
            let mut expected = expected_effects();
            expected["service_account"] = json!("builder");
            expected["annotations"]
                .as_object_mut()
                .unwrap()
                .remove("deckwatch.plugin-sa/vault");
            assert_eq!(plugin_effects(&stored), expected);
            assert_eq!(sent(&kube, "PATCH", WEB, false).len(), 1, "one write");
        } else {
            assert!(events.is_empty(), "{events}");
        }
    }
}

/// mcp-k8s's secure defaults leave out the ServiceAccount token when a
/// create names no ServiceAccount. A plugin that binds the pods to one gets
/// its token mounted, as the REST API does and as mcp-k8s does for a
/// ServiceAccount the call names; an explicit choice in the call stays.
#[tokio::test]
async fn a_plugin_service_account_gets_its_token_on_create() {
    let automount = |args: Value| async move {
        let cluster = Cluster::default();
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), vec![vault()], Some(cluster.kube().client())).await;
        call(&state, "create_deployment", args).await.unwrap();
        let stored = cluster.stored();
        let pod = &stored["spec"]["template"]["spec"];
        assert_eq!(pod["serviceAccountName"], "web-identity");
        pod.get("automountServiceAccountToken").cloned()
    };

    assert_eq!(automount(create_args()).await, None);

    let mut args = create_args();
    args["automount_service_account_token"] = json!(false);
    assert_eq!(automount(args).await, Some(json!(false)));

    let mut args = create_args();
    args["automountServiceAccountToken"] = json!(false);
    assert_eq!(automount(args).await, Some(json!(false)));
}

// ---------------------------------------------------------------------------
// The Deployment's own annotations
// ---------------------------------------------------------------------------

/// The annotation [`opt_in_vault`] acts on.
const OPT_IN: &str = "vault.example.com/inject";

/// [`vault`] as real plugins behave: it acts only on a Deployment whose
/// annotations have [`OPT_IN`] set to `"true"`, and returns nothing for the
/// others.
fn opt_in_vault() -> LoadedPlugin {
    FixturePlugin::new()
        .export(
            "apply",
            Behavior::output_if_annotated(OPT_IN, "true", EVERYTHING),
        )
        .loaded("vault")
}

/// [`plugin_effects`] of a Deployment no plugin changed.
fn no_effects() -> Value {
    json!({
        "annotations": {},
        "env": [],
        "volume_mounts": null,
        "sidecars": [],
        "init_containers": null,
        "volumes": null,
        "service_account": null,
    })
}

async fn rest_create(
    state: &AppState,
    body: Value,
) -> Result<deployments::DeploymentWriteResponse, crate::error::AppError> {
    let req: deployments::CreateDeploymentRequest = serde_json::from_value(body).unwrap();
    let (_, Json(response)) = deployments::create(
        State(state.clone()),
        axum::extract::Path("shop".into()),
        Json(req),
    )
    .await?;
    Ok(response)
}

async fn rest_update(
    state: &AppState,
    body: Value,
) -> Result<deployments::DeploymentWriteResponse, crate::error::AppError> {
    let req: deployments::UpdateDeploymentRequest = serde_json::from_value(body).unwrap();
    let Json(response) = deployments::update(
        State(state.clone()),
        axum::extract::Path(("shop".into(), "web".into())),
        Json(req),
    )
    .await?;
    Ok(response)
}

/// A REST create with the opt-in annotation in `annotations` gets the
/// plugin's changes in that create: one write, with the annotations and
/// everything the plugin adds, then the plugin's objects. Without it, the
/// plugin leaves the Deployment alone.
#[tokio::test]
async fn a_rest_create_with_an_opt_in_annotation_runs_the_plugin_in_that_create() {
    let create = |annotations: Option<Value>| {
        let mut body = json!({
            "name": "web",
            "image": "nginx:1.27",
            "labels": { "deckwatch.io/application": "shop" },
        });
        if let Some(annotations) = annotations {
            body["annotations"] = annotations;
        }
        body
    };

    // Without the annotation.
    let cluster = Cluster::default();
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        dir.path(),
        vec![opt_in_vault()],
        Some(cluster.kube().client()),
    )
    .await;
    let response = rest_create(&state, create(None)).await.unwrap();
    assert!(response.plugin_events.is_empty());
    let stored = cluster.stored();
    assert_eq!(plugin_effects(&stored), no_effects());
    assert!(stored["metadata"].get("annotations").is_none(), "{stored}");

    // With it.
    let cluster = Cluster::default();
    let kube = cluster.kube();
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), vec![opt_in_vault()], Some(kube.client())).await;
    crate::plugin_status::spawn_worker(&state);
    let annotations = json!({ OPT_IN: "true", "team": "shop" });
    let response = rest_create(&state, create(Some(annotations)))
        .await
        .unwrap();
    assert_eq!(response.plugin_events.len(), 1, "the plugin's warning");
    assert_eq!(response.deployment.detail.annotations[OPT_IN], "true");

    assert_eq!(
        sent(&kube, "POST", DEPLOYMENTS, false).len(),
        1,
        "one write"
    );
    let stored = cluster.stored();
    assert_eq!(plugin_effects(&stored), expected_effects());
    assert_eq!(stored["metadata"]["annotations"][OPT_IN], "true");
    assert_eq!(stored["metadata"]["annotations"]["team"], "shop");
    // The Deployment's own annotations, not the pod template's.
    assert!(
        stored["spec"]["template"]["metadata"]
            .get("annotations")
            .is_none(),
        "{stored}"
    );
    assert_followups(&followups(&kube).await);
}

/// A REST update of only `annotations` that adds the opt-in gets the
/// plugin's changes in that same write. The Deployment's other annotations,
/// and the rest of it, its container's resources included, are kept.
#[tokio::test]
async fn a_rest_update_that_adds_the_opt_in_annotation_runs_the_plugin_in_that_write() {
    let mut before = web();
    before["metadata"]["annotations"] = json!({
        "team": "shop",
        "deployment.kubernetes.io/revision": "3",
    });
    let resources = json!({ "requests": { "cpu": "100m" }, "limits": { "memory": "256Mi" } });
    before["spec"]["template"]["spec"]["containers"][0]["resources"] = resources.clone();
    let cluster = Cluster::with(before.clone());
    let kube = cluster.kube();
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), vec![opt_in_vault()], Some(kube.client())).await;
    crate::plugin_status::spawn_worker(&state);

    let response = rest_update(&state, json!({ "annotations": { OPT_IN: "true" } }))
        .await
        .unwrap();
    assert_eq!(response.plugin_events.len(), 1, "the plugin's warning");

    assert_eq!(sent(&kube, "PUT", WEB, false).len(), 1, "one write");
    let stored = cluster.stored();
    assert_eq!(plugin_effects(&stored), expected_effects());
    let annotations = &stored["metadata"]["annotations"];
    assert_eq!(annotations[OPT_IN], "true");
    assert_eq!(annotations["team"], "shop");
    assert_eq!(annotations["deployment.kubernetes.io/revision"], "3");
    let container = &stored["spec"]["template"]["spec"]["containers"][0];
    assert_eq!(container["resources"], resources);
    assert_eq!(container["image"], "nginx:1.27");
    assert_eq!(stored["spec"]["replicas"], 1);
    assert_eq!(
        stored["spec"]["template"]["metadata"],
        before["spec"]["template"]["metadata"]
    );
    assert_followups(&followups(&kube).await);
}

/// `null` removes an annotation, a value replaces one, and the annotations
/// left out are kept. The plugins see the result: removing the opt-in means
/// the plugin no longer acts.
#[tokio::test]
async fn a_rest_update_removes_annotations_set_to_null() {
    let annotated = |annotations: Value| {
        let mut deployment = web();
        deployment["metadata"]["annotations"] = annotations;
        deployment
    };

    let cluster = Cluster::with(annotated(json!({
        OPT_IN: "true",
        "team": "shop",
        "obsolete": "1",
    })));
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        dir.path(),
        vec![opt_in_vault()],
        Some(cluster.kube().client()),
    )
    .await;
    let changes = json!({ "annotations": {
        "obsolete": null,
        "team": "payments",
        "never-there": null,
    } });
    rest_update(&state, changes).await.unwrap();
    let stored = cluster.stored();
    assert_eq!(
        stored["metadata"]["annotations"],
        json!({
            OPT_IN: "true",
            "team": "payments",
            "deckwatch.plugin-env/vault": "FROM_PLUGIN",
            "deckwatch.plugin-sidecar/vault": "agent",
            "deckwatch.plugin-sa/vault": "web-identity",
        })
    );

    // Removing the opt-in, before the plugins run.
    let cluster = Cluster::with(annotated(json!({ OPT_IN: "true" })));
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        dir.path(),
        vec![opt_in_vault()],
        Some(cluster.kube().client()),
    )
    .await;
    let response = rest_update(&state, json!({ "annotations": { OPT_IN: null } }))
        .await
        .unwrap();
    assert!(response.plugin_events.is_empty());
    let stored = cluster.stored();
    assert_eq!(plugin_effects(&stored), no_effects());
    assert!(stored["metadata"].get("annotations").is_none(), "{stored}");
}

/// The annotations deckwatch writes itself to keep track of what plugins
/// and its reconcilers changed can't be set, replaced or removed through
/// `annotations`: 400, naming them, before any plugin runs or anything is
/// written. Sending one with the value it has is no change, and plugins'
/// own keys under deckwatch's domains are fine.
#[tokio::test]
async fn bookkeeping_annotations_are_refused() {
    let mut before = web();
    before["metadata"]["annotations"] = json!({
        "deckwatch.plugin-env/vault": "FROM_PLUGIN",
        "plugins.deckwatch.io/fields-owner": "db-1",
    });
    let cluster = Cluster::with(before.clone());
    let kube = cluster.kube();
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), vec![opt_in_vault()], Some(kube.client())).await;

    let refused = |result: Result<deployments::DeploymentWriteResponse, crate::error::AppError>| {
        let error = result.expect_err("refused");
        let message = error.to_string();
        assert_eq!(
            error.into_response().status(),
            axum::http::StatusCode::BAD_REQUEST
        );
        message
    };

    let message = refused(
        rest_create(
            &state,
            json!({
                "name": "api",
                "image": "nginx:1.27",
                "annotations": { OPT_IN: "true", "deckwatch.plugin-sa/vault": "admin" },
            }),
        )
        .await,
    );
    assert_eq!(
        message,
        "Invalid request: annotation deckwatch.plugin-sa/vault is deckwatch's own bookkeeping \
         (it records what plugins and deckwatch's reconcilers changed) and can't be changed \
         here; leave it out of `annotations`"
    );

    for (changes, keys) in [
        (
            json!({ "plugins.deckwatch.io/fields-owner": "db-2" }),
            "annotation plugins.deckwatch.io/fields-owner is",
        ),
        (
            json!({ "deckwatch.plugin-env/vault": null }),
            "annotation deckwatch.plugin-env/vault is",
        ),
        (
            json!({
                OPT_IN: "true",
                "deckwatch.plugin-sidecar/vault": "agent",
                "observability.deckwatch.io/otel-env": "{}",
            }),
            "annotations deckwatch.plugin-sidecar/vault, observability.deckwatch.io/otel-env are",
        ),
    ] {
        let message = refused(rest_update(&state, json!({ "annotations": changes })).await);
        assert!(message.contains(keys), "{message}");
    }

    // Nothing was written, and no plugin ran.
    assert!(sent(&kube, "POST", DEPLOYMENTS, false).is_empty());
    assert!(sent(&kube, "PUT", WEB, false).is_empty());
    assert_eq!(cluster.stored(), before);

    // A bookkeeping annotation with the value it has, and plugins' opt-in
    // keys, including under `deckwatch.io/` and `*.deckwatch.io/`.
    let mut unchanged = before["metadata"]["annotations"].clone();
    unchanged["deckwatch.io/otel"] = json!("enabled");
    unchanged["example.deckwatch.io/enabled"] = json!("true");
    unchanged["rds.deckwatch.io/enabled"] = json!("true");
    rest_update(&state, json!({ "annotations": unchanged }))
        .await
        .unwrap();
    let stored = cluster.stored();
    assert_eq!(stored["metadata"]["annotations"], unchanged);
}

/// MCP `create_deployment`'s `annotations` are the Deployment's own too: the
/// opt-in annotation gets the plugin's changes into that create.
#[tokio::test]
async fn an_mcp_create_with_an_opt_in_annotation_runs_the_plugin_in_that_create() {
    let cluster = Cluster::default();
    let kube = cluster.kube();
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), vec![opt_in_vault()], Some(kube.client())).await;
    let mut args = create_args();
    args["annotations"] = json!({ OPT_IN: "true" });
    let text = call(&state, "create_deployment", args).await.unwrap();
    assert_warning_fenced(&split(&text).1);

    assert_eq!(
        sent(&kube, "POST", DEPLOYMENTS, false).len(),
        1,
        "one write"
    );
    let stored = cluster.stored();
    assert_eq!(plugin_effects(&stored), expected_effects());
    assert_eq!(stored["metadata"]["annotations"][OPT_IN], "true");
}

/// MCP `create_deployment` refuses deckwatch's bookkeeping annotations as
/// the REST API does, with the same check, before mcp-k8s runs: with no
/// plugin loaded too, when the call goes straight to mcp-k8s.
#[tokio::test]
async fn an_mcp_create_refuses_bookkeeping_annotations() {
    for plugins in [vec![], vec![opt_in_vault()]] {
        let loaded = !plugins.is_empty();
        let cluster = Cluster::default();
        let kube = cluster.kube();
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), plugins, Some(kube.client())).await;
        let mut args = create_args();
        args["annotations"] = json!({
            OPT_IN: "true",
            "deckwatch.plugin-sa/vault": "admin",
            "plugins.deckwatch.io/fields-owner": "db-1",
        });
        let error = call(&state, "create_deployment", args).await.unwrap_err();
        assert_eq!(
            error,
            "annotations deckwatch.plugin-sa/vault, plugins.deckwatch.io/fields-owner are \
             deckwatch's own bookkeeping (they record what plugins and deckwatch's reconcilers \
             changed) and can't be changed here; leave them out of `annotations`",
            "plugins loaded: {loaded}"
        );
        assert!(kube.requests().is_empty(), "{:#?}", kube.requests());
    }
}

/// `web` with these annotations of its own.
fn annotated_web(annotations: Value) -> Value {
    let mut deployment = web();
    deployment["metadata"]["annotations"] = annotations;
    deployment
}

/// MCP `update_deployment` with only `annotations` that adds the opt-in gets
/// the plugin's changes into the same write: mcp-k8s's held patch, with the
/// annotation, plus the plugin's changes, sent once. The same as the REST
/// update.
#[tokio::test]
async fn an_mcp_update_with_only_annotations_opts_in_in_the_same_write() {
    let before = annotated_web(json!({ "team": "shop" }));

    // REST.
    let rest = Cluster::with(before.clone());
    let dir = tempfile::tempdir().unwrap();
    let rest_state = test_state(dir.path(), vec![opt_in_vault()], Some(rest.kube().client())).await;
    rest_update(&rest_state, json!({ "annotations": { OPT_IN: "true" } }))
        .await
        .unwrap();

    // MCP.
    let mcp = Cluster::with(before);
    let kube = mcp.kube();
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), vec![opt_in_vault()], Some(kube.client())).await;
    crate::plugin_status::spawn_worker(&state);
    let args = json!({ "namespace": "shop", "name": "web", "annotations": { OPT_IN: "true" } });
    let text = call(&state, "update_deployment", args).await.unwrap();
    assert_warning_fenced(&split(&text).1);

    let writes = sent(&kube, "PATCH", WEB, false);
    assert_eq!(writes.len(), 1, "one write: {writes:#?}");
    let write = &writes[0];
    assert_eq!(write["metadata"]["resourceVersion"], "1", "a precondition");
    assert_eq!(write["metadata"]["annotations"][OPT_IN], "true");
    assert_eq!(
        write["metadata"]["annotations"]["deckwatch.plugin-sa/vault"],
        "web-identity"
    );
    assert!(
        write["spec"]["template"]["spec"]["containers"]
            .as_array()
            .is_some_and(|c| c.iter().any(|c| c["name"] == "agent")),
        "{write}"
    );
    let stored = mcp.stored();
    assert_eq!(plugin_effects(&stored), expected_effects());
    assert_eq!(stored["metadata"]["annotations"][OPT_IN], "true");
    assert_eq!(stored["metadata"]["annotations"]["team"], "shop");
    assert_eq!(
        stored["metadata"]["annotations"],
        rest.stored()["metadata"]["annotations"]
    );
    assert_eq!(plugin_effects(&rest.stored()), expected_effects());
    assert_followups(&followups(&kube).await);
}

/// A `null` in `update_deployment`'s `annotations` removes the key. With a
/// plugin loaded, the null survives into the patch deckwatch writes, next to
/// the annotations the plugin adds. Removing the opt-in itself means the
/// plugin doesn't act.
#[tokio::test]
async fn an_mcp_update_removing_an_annotation_writes_the_null() {
    let cluster = Cluster::with(annotated_web(json!({ OPT_IN: "true", "obsolete": "1" })));
    let kube = cluster.kube();
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), vec![opt_in_vault()], Some(kube.client())).await;
    let args = json!({ "namespace": "shop", "name": "web", "annotations": { "obsolete": null } });
    call(&state, "update_deployment", args).await.unwrap();

    let writes = sent(&kube, "PATCH", WEB, false);
    assert_eq!(writes.len(), 1, "{writes:#?}");
    let annotations = writes[0]["metadata"]["annotations"]
        .as_object()
        .expect("annotations in the patch");
    assert_eq!(
        annotations.get("obsolete"),
        Some(&Value::Null),
        "{annotations:?}"
    );
    assert_eq!(annotations["deckwatch.plugin-env/vault"], "FROM_PLUGIN");
    let stored = cluster.stored();
    assert!(
        stored["metadata"]["annotations"].get("obsolete").is_none(),
        "{stored}"
    );
    assert_eq!(stored["metadata"]["annotations"][OPT_IN], "true");
    assert_eq!(plugin_effects(&stored), expected_effects());

    // Removing the opt-in.
    let cluster = Cluster::with(annotated_web(json!({ OPT_IN: "true", "team": "shop" })));
    let kube = cluster.kube();
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), vec![opt_in_vault()], Some(kube.client())).await;
    let args = json!({ "namespace": "shop", "name": "web", "annotations": { OPT_IN: null } });
    let text = call(&state, "update_deployment", args).await.unwrap();
    assert!(split(&text).1.is_empty(), "no plugin events: {text}");
    let writes = sent(&kube, "PATCH", WEB, false);
    assert_eq!(writes.len(), 1, "{writes:#?}");
    assert_eq!(
        writes[0]["metadata"]["annotations"].get(OPT_IN),
        Some(&Value::Null)
    );
    let stored = cluster.stored();
    assert_eq!(stored["metadata"]["annotations"], json!({ "team": "shop" }));
    assert_eq!(plugin_effects(&stored), no_effects());
}

/// An `update_deployment` of only `pod_annotations` is accepted, with or
/// without plugins, and changes the pod template's annotations, not the
/// Deployment's.
#[tokio::test]
async fn an_mcp_update_of_only_pod_annotations_is_accepted() {
    for plugins in [vec![], vec![opt_in_vault()]] {
        let loaded = !plugins.is_empty();
        let cluster = Cluster::with(annotated_web(json!({ "team": "shop" })));
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), plugins, Some(cluster.kube().client())).await;
        let args = json!({
            "namespace": "shop",
            "name": "web",
            "pod_annotations": { "prometheus.io/scrape": "true" },
        });
        call(&state, "update_deployment", args)
            .await
            .unwrap_or_else(|e| panic!("plugins loaded: {loaded}: {e}"));
        let stored = cluster.stored();
        assert_eq!(
            stored["spec"]["template"]["metadata"]["annotations"]["prometheus.io/scrape"], "true",
            "plugins loaded: {loaded}"
        );
        assert_eq!(stored["metadata"]["annotations"], json!({ "team": "shop" }));
    }
}

/// MCP `update_deployment` refuses changes to deckwatch's bookkeeping
/// annotations as the REST update does, with the same check, before mcp-k8s
/// runs, with or without plugins. One sent back with the value it has is no
/// change.
#[tokio::test]
async fn an_mcp_update_refuses_bookkeeping_annotations() {
    let before = annotated_web(json!({ "deckwatch.plugin-env/vault": "FROM_PLUGIN" }));
    for plugins in [vec![], vec![opt_in_vault()]] {
        let loaded = !plugins.is_empty();
        let cluster = Cluster::with(before.clone());
        let kube = cluster.kube();
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), plugins, Some(kube.client())).await;

        for (annotations, refused) in [
            (
                json!({ OPT_IN: "true", "deckwatch.plugin-env/vault": null }),
                "annotation deckwatch.plugin-env/vault is",
            ),
            (
                json!({ "deckwatch.plugin-sa/vault": "admin", "team": "shop" }),
                "annotation deckwatch.plugin-sa/vault is",
            ),
        ] {
            let args = json!({ "namespace": "shop", "name": "web", "annotations": annotations });
            let error = call(&state, "update_deployment", args).await.unwrap_err();
            assert!(
                error.starts_with(refused),
                "plugins loaded: {loaded}: {error}"
            );
            assert!(
                error.ends_with("can't be changed here; leave it out of `annotations`"),
                "{error}"
            );
        }
        // Nothing but reading the Deployment.
        let methods: Vec<String> = kube.requests().into_iter().map(|r| r.method).collect();
        assert!(methods.iter().all(|m| m == "GET"), "{methods:?}");
        assert_eq!(cluster.stored(), before);

        let args = json!({
            "namespace": "shop",
            "name": "web",
            "annotations": { "deckwatch.plugin-env/vault": "FROM_PLUGIN", "team": "shop" },
        });
        call(&state, "update_deployment", args)
            .await
            .unwrap_or_else(|e| panic!("plugins loaded: {loaded}: {e}"));
        assert_eq!(
            cluster.stored()["metadata"]["annotations"],
            json!({ "deckwatch.plugin-env/vault": "FROM_PLUGIN", "team": "shop" })
        );
    }
}

// ---------------------------------------------------------------------------
// The tool definition
// ---------------------------------------------------------------------------

/// Deckwatch's `update_deployment` lists `annotations`, the Deployment's own
/// (a null removes a key), naming the bookkeeping annotations it refuses, and
/// `pod_annotations`, the pod template's.
#[test]
fn update_deployment_lists_annotations_and_pod_annotations() {
    let served = served_tool_definitions()
        .into_iter()
        .find(|t| t["name"] == "update_deployment")
        .expect("update_deployment is served");
    let props = &served["inputSchema"]["properties"];
    let annotations = &props["annotations"];
    assert_eq!(
        annotations["additionalProperties"]["type"],
        json!(["string", "null"])
    );
    let description = annotations["description"].as_str().unwrap();
    assert!(
        description.contains("on the Deployment itself (metadata.annotations)"),
        "{description}"
    );
    assert!(
        description.contains(&deployments::bookkeeping_annotations_list()),
        "{description}"
    );
    let pod = props["pod_annotations"]["description"].as_str().unwrap();
    assert!(
        pod.contains("pod template (spec.template.metadata.annotations)"),
        "{pod}"
    );
}

/// Deckwatch serves `create_deployment` with mcp-k8s's definition, so audit
/// rows record its arguments as mcp-k8s declares them.
#[test]
fn create_deployment_is_served_with_mcp_k8s_definition() {
    let served = served_tool_definitions()
        .into_iter()
        .find(|t| t["name"] == "create_deployment")
        .expect("create_deployment is served");
    let upstream = mcp_k8s::resources::deployment::tool_definitions()
        .into_iter()
        .find(|t| t["name"] == "create_deployment")
        .unwrap();
    assert_eq!(served, upstream);
    assert!(served["inputSchema"]["properties"]["annotations"].is_object());
}
