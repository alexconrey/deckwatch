//! deckwatch's own ingress tools against the workload guardrails (#420):
//! `create_ingress`, `update_ingress`, `create_ingress_template`,
//! `update_ingress_template` and `create_application` with `ingress_host`
//! build their Ingresses themselves, so they check them as mcp-k8s's ingress
//! tools check theirs. Through the real `tools/call` handler, with a fake
//! Kubernetes API.

use std::collections::BTreeMap;

use sea_orm::EntityTrait;
use serde_json::{json, Value};

use super::*;
use crate::handlers::mcp_guardrails::McpGuardrails;
use crate::plugin_fixture::fake_kube::{status, FakeKube};
use crate::plugin_fixture::test_state;

const SNIPPET: &str = "nginx.ingress.kubernetes.io/configuration-snippet";
const INGRESSES: &str = "/apis/networking.k8s.io/v1/namespaces/prod/ingresses";
const SERVICES: &str = "/api/v1/namespaces/prod/services";

/// The rejection, with the deckwatch setting that would allow it.
const REJECTED: &str = "rejected by the mcp-k8s workload policy";
const EXCEPTION_HINT: &str =
    "allow_ingress_snippets is an exception to add (mcp_tuning.guardrails.exceptions)";

/// Ingress `web` in `prod`, as the API server returns it.
fn existing_ingress() -> Value {
    json!({
        "apiVersion": "networking.k8s.io/v1",
        "kind": "Ingress",
        "metadata": {
            "name": "web", "namespace": "prod", "resourceVersion": "7",
            "annotations": {"nginx.ingress.kubernetes.io/ssl-redirect": "true"}
        },
        "spec": {
            "ingressClassName": "nginx",
            "rules": [{"host": "web.example.com", "http": {"paths": [{
                "path": "/", "pathType": "Prefix",
                "backend": {"service": {"name": "web", "port": {"number": 80}}}
            }]}}]
        }
    })
}

fn empty_list(kind: &str, api_version: &str) -> Value {
    json!({"apiVersion": api_version, "kind": kind, "metadata": {}, "items": []})
}

/// A cluster with Ingress `web` and no Services in `prod`: creates and
/// replaces succeed, echoing what was sent, unless `ingress_create` says
/// otherwise.
fn cluster_with(ingress_create: Option<(u16, Value)>) -> FakeKube {
    FakeKube::new(move |method, path, body| match (method, path) {
        ("GET", p) if p == format!("{INGRESSES}/web") => Some((200, existing_ingress())),
        ("PUT", p) if p == format!("{INGRESSES}/web") => Some((200, body.clone())),
        ("POST", p) if p == INGRESSES => Some(
            ingress_create
                .clone()
                .unwrap_or_else(|| (201, body.clone())),
        ),
        ("POST", p) if p == SERVICES => Some((201, body.clone())),
        ("GET", "/apis/apps/v1/namespaces/prod/deployments") => {
            Some((200, empty_list("DeploymentList", "apps/v1")))
        }
        ("GET", "/apis/batch/v1/namespaces/prod/cronjobs") => {
            Some((200, empty_list("CronJobList", "batch/v1")))
        }
        _ => None,
    })
}

fn cluster() -> FakeKube {
    cluster_with(None)
}

/// The writes the tools sent: (method, path, body).
fn writes(kube: &FakeKube) -> Vec<(String, String, Value)> {
    kube.requests()
        .into_iter()
        .filter(|r| r.method != "GET")
        .map(|r| (r.method, r.path, r.body))
        .collect()
}

/// The Ingress body of the one write to `path` by `method`.
fn sent_ingress(kube: &FakeKube, method: &str, path: &str) -> Value {
    let sent: Vec<Value> = writes(kube)
        .into_iter()
        .filter(|(m, p, _)| m == method && p == path)
        .map(|(_, _, body)| body)
        .collect();
    assert_eq!(sent.len(), 1, "{method} {path}: {:?}", writes(kube));
    sent[0].clone()
}

async fn state_for(kube: &FakeKube) -> (tempfile::TempDir, AppState) {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), vec![], Some(kube.client())).await;
    (dir, state)
}

/// Store ingress templates (as the Settings page can) and guardrails.
async fn configure(
    state: &AppState,
    templates: Vec<settings::IngressTemplate>,
    guardrails: Option<McpGuardrails>,
) {
    let mut s = settings::load_settings_from_db(state).await;
    s.ingress_templates = templates;
    s.mcp_tuning.guardrails = guardrails.map(|g| g.validated().unwrap());
    settings::upsert_settings_to_db_pub(&state.db, &s)
        .await
        .unwrap();
}

fn template(
    name: &str,
    annotations: &[(&str, &str)],
    is_default: bool,
) -> settings::IngressTemplate {
    settings::IngressTemplate {
        name: name.to_string(),
        ingress_class: Some("nginx".to_string()),
        annotations: annotations
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        is_default,
    }
}

async fn templates(state: &AppState) -> BTreeMap<String, BTreeMap<String, String>> {
    settings::load_settings_from_db(state)
        .await
        .ingress_templates
        .into_iter()
        .map(|t| (t.name, t.annotations))
        .collect()
}

async fn applications_in_db(state: &AppState) -> Vec<String> {
    crate::entities::applications::Entity::find()
        .all(&state.db)
        .await
        .unwrap()
        .into_iter()
        .map(|a| a.id)
        .collect()
}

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

fn assert_snippet_refused(what: &str, error: &str) {
    assert!(error.contains(REJECTED), "{what}: {error}");
    assert!(
        error.contains("snippet annotations inject raw proxy configuration"),
        "{what}: {error}"
    );
    assert!(error.contains(SNIPPET), "{what}: {error}");
    assert!(error.contains(EXCEPTION_HINT), "{what}: {error}");
}

fn create_ingress_args(annotations: Value) -> Value {
    json!({
        "namespace": "prod", "name": "web", "host": "web.example.com",
        "service_name": "web", "service_port": 8080, "annotations": annotations
    })
}

// ---------------------------------------------------------------------------
// Refused: a snippet annotation, on every path
// ---------------------------------------------------------------------------

/// A snippet annotation from the call is refused by each tool that takes
/// annotations, before anything is written: no Ingress, no backend Service,
/// no template.
#[tokio::test]
async fn a_snippet_annotation_from_the_call_is_refused_by_every_tool() {
    let kube = cluster();
    let (_dir, state) = state_for(&kube).await;
    configure(&state, vec![template("internal", &[], false)], None).await;
    let snippet = json!({ SNIPPET: "more_set_headers \"X-Debug: 1\";" });

    let cases = [
        ("create_ingress", create_ingress_args(snippet.clone())),
        (
            "update_ingress",
            json!({
                "namespace": "prod", "name": "web", "service_name": "web",
                "annotations": snippet.clone()
            }),
        ),
        (
            "create_ingress_template",
            json!({ "name": "snippets", "annotations": snippet.clone(), "is_default": true }),
        ),
        (
            "update_ingress_template",
            json!({ "name": "internal", "annotations": snippet.clone() }),
        ),
    ];
    for (tool, args) in cases {
        let error = call(&state, tool, args).await.unwrap_err();
        assert_snippet_refused(tool, &error);
    }
    assert!(
        writes(&kube).is_empty(),
        "nothing was written: {:?}",
        writes(&kube)
    );
    assert_eq!(
        templates(&state).await,
        BTreeMap::from([("internal".to_string(), BTreeMap::new())]),
        "no template was saved or changed"
    );
}

/// The template's annotations go on the Ingress too: a snippet in the named
/// template, or in the default one, is refused for `create_ingress` and for
/// `create_application`'s Ingress. The application isn't created either.
#[tokio::test]
async fn a_snippet_annotation_from_an_ingress_template_is_refused() {
    let snippet = [(SNIPPET, "proxy_set_header X-Debug 1;")];
    for (named, templates) in [
        (true, vec![template("snippets", &snippet, false)]),
        (false, vec![template("snippets", &snippet, true)]),
    ] {
        let kube = cluster();
        let (_dir, state) = state_for(&kube).await;
        // Saved through the Settings page, which these checks don't cover.
        configure(&state, templates, None).await;

        let mut args = create_ingress_args(json!({}));
        if named {
            args["template"] = json!("snippets");
        }
        let error = call(&state, "create_ingress", args).await.unwrap_err();
        assert_snippet_refused("create_ingress with the template", &error);

        let mut args = json!({
            "namespace": "prod", "name": "web", "create_deployment": false,
            "ingress_host": "web.example.com"
        });
        if named {
            args["ingress_template"] = json!("snippets");
        }
        let error = call(&state, "create_application", args).await.unwrap_err();
        assert_snippet_refused("create_application", &error);
        assert!(error.contains("nothing was created"), "{error}");

        assert!(writes(&kube).is_empty(), "{:?}", writes(&kube));
        assert!(applications_in_db(&state).await.is_empty());
    }
}

/// The other ingress rules mcp-k8s applies: nginx configuration in an
/// ingress-nginx annotation's value, and characters that inject proxy
/// configuration in a path.
#[tokio::test]
async fn nginx_configuration_in_values_and_paths_is_refused() {
    let kube = cluster();
    let (_dir, state) = state_for(&kube).await;

    let value = create_ingress_args(json!({
        "nginx.ingress.kubernetes.io/rewrite-target": "/; deny all"
    }));
    let error = call(&state, "create_ingress", value).await.unwrap_err();
    assert!(error.contains(REJECTED), "{error}");
    assert!(
        error.contains("which can inject nginx configuration"),
        "{error}"
    );
    assert!(error.contains(EXCEPTION_HINT), "{error}");

    let mut path = create_ingress_args(json!({}));
    path["path"] = json!("/api;");
    let error = call(&state, "create_ingress", path).await.unwrap_err();
    assert!(
        error.contains("spec.rules[0].http.paths[0].path"),
        "{error}"
    );
    assert!(error.contains(EXCEPTION_HINT), "{error}");

    let update = json!({
        "namespace": "prod", "name": "web", "service_name": "web", "path": "/a b"
    });
    let error = call(&state, "update_ingress", update).await.unwrap_err();
    assert!(
        error.contains("spec.rules[0].http.paths[0].path"),
        "{error}"
    );

    assert!(writes(&kube).is_empty(), "{:?}", writes(&kube));
}

// ---------------------------------------------------------------------------
// Allowed
// ---------------------------------------------------------------------------

/// A clean Ingress goes through: the backend Service, then the Ingress with
/// the template's annotations merged in. An update replaces the Ingress as
/// read, with the call's annotations.
#[tokio::test]
async fn a_clean_ingress_passes() {
    let kube = cluster();
    let (_dir, state) = state_for(&kube).await;
    let internal = [("nginx.ingress.kubernetes.io/ssl-redirect", "true")];
    configure(&state, vec![template("internal", &internal, true)], None).await;

    let mut args = create_ingress_args(json!({
        "nginx.ingress.kubernetes.io/rewrite-target": "/",
        "nginx.ingress.kubernetes.io/auth-url": "https://auth.example.com/check"
    }));
    args["template"] = json!("internal");
    let text = call(&state, "create_ingress", args).await.unwrap();
    assert!(text.contains("web.example.com"), "{text}");
    let service = sent_ingress(&kube, "POST", SERVICES);
    assert_eq!(service["metadata"]["name"], "web");
    let ingress = sent_ingress(&kube, "POST", INGRESSES);
    assert_eq!(
        ingress["metadata"]["annotations"],
        json!({
            "nginx.ingress.kubernetes.io/ssl-redirect": "true",
            "nginx.ingress.kubernetes.io/rewrite-target": "/",
            "nginx.ingress.kubernetes.io/auth-url": "https://auth.example.com/check"
        })
    );
    assert_eq!(ingress["spec"]["ingressClassName"], "nginx");

    let update = json!({
        "namespace": "prod", "name": "web", "service_name": "web", "path": "/app",
        "ingress_class": "nginx",
        "annotations": {"nginx.ingress.kubernetes.io/proxy-body-size": "8m"}
    });
    call(&state, "update_ingress", update).await.unwrap();
    let replaced = sent_ingress(&kube, "PUT", &format!("{INGRESSES}/web"));
    assert_eq!(replaced["metadata"]["resourceVersion"], "7");
    assert_eq!(
        replaced["metadata"]["annotations"],
        json!({"nginx.ingress.kubernetes.io/proxy-body-size": "8m"})
    );
    assert_eq!(
        replaced["spec"]["rules"][0]["http"]["paths"][0]["path"],
        "/app"
    );

    // Templates.
    let clean = json!({"nginx.ingress.kubernetes.io/proxy-read-timeout": "60"});
    call(
        &state,
        "create_ingress_template",
        json!({ "name": "slow", "annotations": clean.clone() }),
    )
    .await
    .unwrap();
    call(
        &state,
        "update_ingress_template",
        json!({ "name": "internal", "is_default": false }),
    )
    .await
    .unwrap();
    let saved = templates(&state).await;
    assert_eq!(saved.len(), 2);
    assert_eq!(json!(saved["slow"]), clean);
}

#[tokio::test]
async fn create_application_creates_a_clean_ingress() {
    let kube = cluster();
    let (_dir, state) = state_for(&kube).await;
    let internal = [("nginx.ingress.kubernetes.io/ssl-redirect", "true")];
    configure(&state, vec![template("internal", &internal, false)], None).await;

    let text = call(
        &state,
        "create_application",
        json!({
            "namespace": "prod", "name": "web", "create_deployment": false,
            "ingress_host": "web.example.com", "ingress_template": "internal"
        }),
    )
    .await
    .unwrap();
    let detail: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(detail["name"], "web");
    let ingress = sent_ingress(&kube, "POST", INGRESSES);
    assert_eq!(ingress["spec"]["rules"][0]["host"], "web.example.com");
    assert_eq!(
        ingress["metadata"]["annotations"],
        json!({"nginx.ingress.kubernetes.io/ssl-redirect": "true"})
    );
    assert_eq!(applications_in_db(&state).await, ["prod/web"]);
}

/// An admin can let snippets through, with the exception or the permissive
/// policy; the tools then write them.
#[tokio::test]
async fn the_exception_or_the_permissive_policy_allows_snippets() {
    let snippet = json!({ SNIPPET: "more_set_headers \"X-Debug: 1\";" });
    for guardrails in [
        McpGuardrails {
            exceptions: vec!["allow_ingress_snippets".to_string()],
            ..Default::default()
        },
        McpGuardrails {
            workload_policy: mcp_guardrails::WorkloadPolicyMode::Permissive,
            ..Default::default()
        },
    ] {
        let kube = cluster();
        let (_dir, state) = state_for(&kube).await;
        configure(&state, vec![], Some(guardrails)).await;

        call(
            &state,
            "create_ingress",
            create_ingress_args(snippet.clone()),
        )
        .await
        .unwrap();
        let ingress = sent_ingress(&kube, "POST", INGRESSES);
        assert_eq!(ingress["metadata"]["annotations"], snippet);
        call(
            &state,
            "create_ingress_template",
            json!({ "name": "snippets", "annotations": snippet.clone() }),
        )
        .await
        .unwrap();
        assert_eq!(json!(templates(&state).await["snippets"]), snippet);
    }
}

// ---------------------------------------------------------------------------
// create_application reports its Ingress
// ---------------------------------------------------------------------------

/// The application is created before its Ingress. When the Ingress then
/// fails, the call fails and says what exists, instead of reporting success.
#[tokio::test]
async fn create_application_reports_an_ingress_failure() {
    let kube = cluster_with(Some(status(409, "AlreadyExists")));
    let (_dir, state) = state_for(&kube).await;

    let error = call(
        &state,
        "create_application",
        json!({
            "namespace": "prod", "name": "web", "create_deployment": false,
            "ingress_host": "web.example.com"
        }),
    )
    .await
    .unwrap_err();
    assert!(
        error.starts_with(
            "Application 'web' was created in namespace 'prod', but its Ingress wasn't:"
        ),
        "{error}"
    );
    assert!(error.contains("AlreadyExists"), "{error}");
    assert!(error.contains("create_ingress"), "{error}");
    assert!(
        error.contains("\"name\": \"web\""),
        "the application: {error}"
    );
    assert_eq!(applications_in_db(&state).await, ["prod/web"]);
    // It tried: the Service, then the Ingress.
    let tried: Vec<(String, String)> = writes(&kube).into_iter().map(|(m, p, _)| (m, p)).collect();
    assert_eq!(
        tried,
        [
            ("POST".to_string(), SERVICES.to_string()),
            ("POST".to_string(), INGRESSES.to_string())
        ]
    );
}
