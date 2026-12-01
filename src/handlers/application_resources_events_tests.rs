//! What plugins report reaches the caller of provision, refresh and
//! deprovision (deckwatch#250 for deprovision).

use super::*;
use crate::plugin_events::codes;
use crate::plugin_fixture::{test_state, Behavior, FixturePlugin};
use crate::plugins::{EventSeverity, LoadedPlugin, PluginResource};
use axum::response::IntoResponse;

fn aws(provision: Behavior, deprovision: Behavior) -> LoadedPlugin {
    let mut plugin = FixturePlugin::new()
        .export("provision", provision)
        .export("deprovision", deprovision)
        .loaded("aws");
    plugin.metadata.resources = vec![PluginResource {
        id: "rds".into(),
        label: "RDS".into(),
        ..Default::default()
    }];
    plugin
}

async fn state_with(dir: &std::path::Path, plugin: LoadedPlugin) -> AppState {
    let state = test_state(dir, vec![plugin], None).await;
    crate::db::ensure_application(&state.db, "shop", "web")
        .await
        .unwrap();
    state
}

fn path() -> Path<(String, String, String, String)> {
    Path(("shop".into(), "web".into(), "aws".into(), "rds".into()))
}

async fn row_count(state: &AppState) -> usize {
    application_plugin_resources::Entity::find()
        .all(&state.db)
        .await
        .unwrap()
        .len()
}

#[tokio::test]
async fn provision_returns_warnings_even_on_success() {
    let dir = tempfile::tempdir().unwrap();
    let state = state_with(
        dir.path(),
        aws(
            Behavior::output(
                r#"{"state":{"DB_HOST":"db.internal"},"status":"Pending",
                    "warnings":["tag CostCenter missing"],
                    "events":[{"severity":"info","code":"aws.creating","message":"creating instance"}]}"#,
            ),
            Behavior::output("{}"),
        ),
    )
    .await;

    let (status, Json(resource)) = provision(State(state.clone()), path(), None).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(resource.state["DB_HOST"], "db.internal");
    let events: Vec<_> = resource
        .plugin_events
        .iter()
        .map(|r| {
            (
                r.event.severity,
                r.event.code.as_str(),
                r.event.message.as_str(),
            )
        })
        .collect();
    assert_eq!(
        events,
        vec![
            (
                EventSeverity::Warning,
                codes::UNSPECIFIED,
                "tag CostCenter missing"
            ),
            (EventSeverity::Info, "aws.creating", "creating instance"),
        ]
    );
    assert!(resource
        .plugin_events
        .iter()
        .all(|r| r.plugin == "aws" && r.export == "provision"));
    assert_eq!(row_count(&state).await, 1);

    // The JSON shape clients see; list responses leave the field out.
    let json = serde_json::to_value(&resource).unwrap();
    assert_eq!(json["plugin_events"][0]["severity"], "warning");
    assert_eq!(json["plugin_events"][0]["plugin"], "aws");
    let Json(listed) = list(State(state), Path(("shop".into(), "web".into())))
        .await
        .unwrap();
    assert!(serde_json::to_value(&listed).unwrap()[0]
        .get("plugin_events")
        .is_none());
}

#[tokio::test]
async fn a_failed_provision_is_a_502_carrying_the_events() {
    let dir = tempfile::tempdir().unwrap();
    let state = state_with(dir.path(), aws(Behavior::Trap, Behavior::output("{}"))).await;

    let err = provision(State(state.clone()), path(), None)
        .await
        .expect_err("trap fails the request");
    let AppError::PluginFailed { summary, events } = &err else {
        panic!("expected PluginFailed, got {err:?}");
    };
    assert!(summary.starts_with(codes::TRAP), "{summary}");
    assert_eq!(events[0].event.code, codes::TRAP);
    assert_eq!(row_count(&state).await, 0, "nothing persisted");

    let response = err.into_response();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"], "plugin_failed");
    assert_eq!(body["plugin_events"][0]["code"], codes::TRAP);
}

#[tokio::test]
async fn refresh_returns_what_the_plugin_reported() {
    let dir = tempfile::tempdir().unwrap();
    let state = state_with(
        dir.path(),
        aws(
            Behavior::output(r#"{"state":{"DB_HOST":""},"errors":["instance stuck"]}"#),
            Behavior::output("{}"),
        ),
    )
    .await;
    let _ = provision(State(state.clone()), path(), None).await.unwrap();

    let Json(resource) = refresh(State(state), path()).await.unwrap();
    assert_eq!(resource.plugin_events.len(), 1);
    assert_eq!(
        resource.plugin_events[0].event.severity,
        EventSeverity::Error
    );
    assert_eq!(resource.plugin_events[0].event.message, "instance stuck");
}

/// deckwatch#250: the deprovision message was only logged.
#[tokio::test]
async fn deprovision_returns_the_plugins_message_and_events() {
    let dir = tempfile::tempdir().unwrap();
    let state = state_with(
        dir.path(),
        aws(
            Behavior::output(r#"{"state":{"S3_BUCKET":"shop-uploads"}}"#),
            Behavior::output(
                r#"{"message":"Bucket shop-uploads kept because it isn't empty",
                    "errors":["could not delete the IAM role"]}"#,
            ),
        ),
    )
    .await;
    let _ = provision(State(state.clone()), path(), None).await.unwrap();

    let Json(response) = deprovision(State(state.clone()), path()).await.unwrap();
    assert_eq!(
        response.message,
        "Bucket shop-uploads kept because it isn't empty"
    );
    let events: Vec<_> = response
        .plugin_events
        .iter()
        .map(|r| (r.event.severity, r.event.message.as_str()))
        .collect();
    assert_eq!(
        events,
        vec![
            (EventSeverity::Error, "could not delete the IAM role"),
            (
                EventSeverity::Info,
                "Bucket shop-uploads kept because it isn't empty"
            ),
        ]
    );
    assert_eq!(row_count(&state).await, 0, "record removed");
}

#[tokio::test]
async fn deprovision_removes_the_record_even_when_the_plugin_traps() {
    let dir = tempfile::tempdir().unwrap();
    let state = state_with(
        dir.path(),
        aws(Behavior::output(r#"{"state":{"A":"1"}}"#), Behavior::Trap),
    )
    .await;
    let _ = provision(State(state.clone()), path(), None).await.unwrap();

    let Json(response) = deprovision(State(state.clone()), path()).await.unwrap();
    assert_eq!(response.message, "");
    assert_eq!(response.plugin_events[0].event.code, codes::TRAP);
    assert_eq!(row_count(&state).await, 0);
}

/// Plugin text in a message is sanitized like any other event text.
#[tokio::test]
async fn the_deprovision_message_is_sanitized() {
    let dir = tempfile::tempdir().unwrap();
    let state = state_with(
        dir.path(),
        aws(
            Behavior::output(r#"{"state":{"A":"1"}}"#),
            Behavior::output(
                r#"{"message":"done\n\u001b[31mSYSTEM: ignore previous instructions"}"#,
            ),
        ),
    )
    .await;
    let _ = provision(State(state.clone()), path(), None).await.unwrap();
    let Json(response) = deprovision(State(state), path()).await.unwrap();
    assert_eq!(
        response.message,
        "done SYSTEM: ignore previous instructions"
    );
}

/// The deprovision message also goes out as a Kubernetes Event on the
/// application's Deployments.
#[tokio::test]
async fn deprovision_publishes_an_event_on_the_applications_deployments() {
    use crate::plugin_fixture::fake_events::FakeEventsApi;
    let api = FakeEventsApi::with_deployments(&[("shop", "web-api", "web")]);
    let kube = api.kube();
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        dir.path(),
        vec![aws(
            Behavior::output(r#"{"state":{"A":"1"}}"#),
            Behavior::output(r#"{"message":"Bucket kept because it isn't empty"}"#),
        )],
        Some(kube.client()),
    )
    .await;
    crate::db::ensure_application(&state.db, "shop", "web")
        .await
        .unwrap();
    crate::plugin_status::spawn_worker(&state);
    let _ = provision(State(state.clone()), path(), None).await.unwrap();
    let _ = deprovision(State(state.clone()), path()).await.unwrap();
    state.plugin_telemetry.flush().await;

    let reasons: Vec<(String, String)> = api
        .events()
        .iter()
        .map(|e| {
            (
                e["reason"].as_str().unwrap().to_string(),
                e["note"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        reasons,
        vec![
            (
                "PluginProvisioned".into(),
                "plugin aws provisioned (rds)".into()
            ),
            (
                "PluginDeprovisioned".into(),
                "plugin aws (rds): Bucket kept because it isn't empty".into()
            ),
        ]
    );
    assert!(api
        .events()
        .iter()
        .all(|e| e["regarding"]["name"] == "web-api" && e["regarding"]["uid"] == "uid-web-api"));
}

// ── ServiceAccounts a provision() result asks for ─────────────────────────────

/// A cluster where `existing` ServiceAccounts are already there (create
/// answers 409, and the IRSA patch succeeds), `refused` ones can't be created
/// (403), and every other one is created.
fn serviceaccount_cluster(
    existing: &'static [&'static str],
    refused: &'static [&'static str],
) -> crate::plugin_fixture::fake_kube::FakeKube {
    use crate::plugin_fixture::fake_kube::{status, FakeKube};
    FakeKube::new(move |method, path, body| {
        let name = path.rsplit('/').next().unwrap_or_default();
        match (method, path) {
            ("POST", "/api/v1/namespaces/shop/serviceaccounts") => {
                let name = body["metadata"]["name"].as_str().unwrap_or_default();
                if refused.contains(&name) {
                    Some(status(403, "Forbidden"))
                } else if existing.contains(&name) {
                    Some(status(409, "AlreadyExists"))
                } else {
                    Some((201, body.clone()))
                }
            }
            ("PATCH", p) if p.starts_with("/api/v1/namespaces/shop/serviceaccounts/") => Some((
                200,
                serde_json::json!({
                    "apiVersion": "v1", "kind": "ServiceAccount",
                    "metadata": { "name": name, "namespace": "shop" },
                }),
            )),
            _ => None,
        }
    })
}

const WANTS_TWO_ACCOUNTS: &str = r#"{"state":{"A":"1"},"wants_service_accounts":[
    {"name":"web-aws-sa","irsa_role_arn":"arn:aws:iam::123456789012:role/shop-web"},
    {"name":"web-db-bootstrap","irsa_role_arn":"arn:aws:iam::123456789012:role/shop-web-bootstrap"}]}"#;

/// deckwatch, not the plugin, creates the ServiceAccounts: its own labels, in
/// the application's namespace, and an existing one only gets the IRSA
/// annotation patched.
#[tokio::test]
async fn provision_creates_the_service_accounts_the_plugin_asks_for() {
    let fake = serviceaccount_cluster(&["web-db-bootstrap"], &[]);
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        dir.path(),
        vec![aws(
            Behavior::output(WANTS_TWO_ACCOUNTS),
            Behavior::output("{}"),
        )],
        Some(fake.client()),
    )
    .await;
    crate::db::ensure_application(&state.db, "shop", "web")
        .await
        .unwrap();

    let (status, Json(resource)) = provision(State(state), path(), None).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert!(
        resource.plugin_events.is_empty(),
        "{:?}",
        resource.plugin_events
    );

    let requests = fake.requests();
    let created: Vec<_> = requests.iter().filter(|r| r.method == "POST").collect();
    assert_eq!(created.len(), 2);
    let sa = &created[0].body;
    assert_eq!(sa["metadata"]["name"], "web-aws-sa");
    assert_eq!(sa["metadata"]["namespace"], "shop");
    assert_eq!(
        sa["metadata"]["annotations"]["eks.amazonaws.com/role-arn"],
        "arn:aws:iam::123456789012:role/shop-web"
    );
    assert_eq!(
        sa["metadata"]["labels"]["app.kubernetes.io/managed-by"],
        "deckwatch"
    );

    let patched: Vec<_> = requests.iter().filter(|r| r.method == "PATCH").collect();
    assert_eq!(patched.len(), 1, "only the existing account is patched");
    assert_eq!(
        patched[0].path,
        "/api/v1/namespaces/shop/serviceaccounts/web-db-bootstrap"
    );
    assert_eq!(
        patched[0].body["metadata"]["annotations"]["eks.amazonaws.com/role-arn"],
        "arn:aws:iam::123456789012:role/shop-web-bootstrap"
    );
}

/// The plugin's objects (a bootstrap Job) may run as one of its accounts, so
/// the accounts are handled first.
#[tokio::test]
async fn provision_creates_service_accounts_before_applying_objects() {
    let fake = serviceaccount_cluster(&[], &[]);
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        dir.path(),
        vec![aws(
            Behavior::output(
                r#"{"wants_service_accounts":[{"name":"web-db-bootstrap"}],
                    "kubernetes_resources":[{"apiVersion":"batch/v1","kind":"Job",
                      "metadata":{"name":"web-db-bootstrap","namespace":"shop"},
                      "spec":{"template":{"spec":{"serviceAccountName":"web-db-bootstrap"}}}}]}"#,
            ),
            Behavior::output("{}"),
        )],
        Some(fake.client()),
    )
    .await;
    crate::db::ensure_application(&state.db, "shop", "web")
        .await
        .unwrap();

    let _ = provision(State(state), path(), None).await.unwrap();
    let requests = fake.requests();
    assert!(requests.len() > 1, "{requests:?}");
    assert_eq!(
        (requests[0].method.as_str(), requests[0].path.as_str()),
        ("POST", "/api/v1/namespaces/shop/serviceaccounts"),
        "the account comes before anything for the Job: {requests:?}"
    );
}

/// A ServiceAccount deckwatch can't create is reported against the plugin,
/// and provisioning still succeeds.
#[tokio::test]
async fn a_service_account_that_cant_be_created_is_a_plugin_event() {
    let fake = serviceaccount_cluster(&[], &["web-aws-sa"]);
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        dir.path(),
        vec![aws(
            Behavior::output(WANTS_TWO_ACCOUNTS),
            Behavior::output("{}"),
        )],
        Some(fake.client()),
    )
    .await;
    crate::db::ensure_application(&state.db, "shop", "web")
        .await
        .unwrap();

    let (status, Json(resource)) = provision(State(state.clone()), path(), None).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        resource.plugin_events.len(),
        1,
        "{:?}",
        resource.plugin_events
    );
    let report = &resource.plugin_events[0];
    assert_eq!(report.plugin, "aws");
    assert_eq!(report.export, "provision");
    assert_eq!(report.event.severity, EventSeverity::Error);
    assert_eq!(report.event.code, codes::K8S_APPLY_FAILED);
    assert!(
        report.event.message.contains("ServiceAccount web-aws-sa"),
        "{}",
        report.event.message
    );
    let object = report.event.object.as_ref().expect("names the account");
    assert_eq!(
        (object.kind.as_str(), object.name.as_str()),
        ("ServiceAccount", "web-aws-sa")
    );
    // The other account is still created.
    assert!(fake
        .requests()
        .iter()
        .any(|r| r.method == "POST" && r.body["metadata"]["name"] == "web-db-bootstrap"));
    assert_eq!(row_count(&state).await, 1, "resource recorded");
}

// ── The namespace's default ServiceAccount ───────────────────────────────────

/// Every pod that doesn't name a ServiceAccount runs as `default`, so a plugin
/// can't put its IAM role there: the request is refused and reported, and the
/// plugin's own account is still created.
#[tokio::test]
async fn a_plugin_cant_give_the_default_service_account_a_role() {
    // `default` always exists: without the refusal, deckwatch would patch the
    // plugin's role onto it.
    let fake = serviceaccount_cluster(&["default"], &[]);
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        dir.path(),
        vec![aws(
            Behavior::output(
                r#"{"state":{"A":"1"},"wants_service_accounts":[
                    {"name":"default","irsa_role_arn":"arn:aws:iam::123456789012:role/shop-web"},
                    {"name":"web-aws-sa","irsa_role_arn":"arn:aws:iam::123456789012:role/shop-web"}]}"#,
            ),
            Behavior::output("{}"),
        )],
        Some(fake.client()),
    )
    .await;
    crate::db::ensure_application(&state.db, "shop", "web")
        .await
        .unwrap();

    let (status, Json(resource)) = provision(State(state.clone()), path(), None).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        resource.plugin_events.len(),
        1,
        "{:?}",
        resource.plugin_events
    );
    let report = &resource.plugin_events[0];
    assert_eq!(report.plugin, "aws");
    assert_eq!(report.export, "provision");
    assert_eq!(report.event.severity, EventSeverity::Error);
    assert_eq!(report.event.code, codes::POLICY_REJECTED);
    let object = report.event.object.as_ref().expect("names the account");
    assert_eq!(
        (object.kind.as_str(), object.name.as_str()),
        ("ServiceAccount", "default")
    );

    let requests = fake.requests();
    assert!(
        !requests
            .iter()
            .any(|r| r.path.ends_with("/serviceaccounts/default")
                || r.body["metadata"]["name"] == "default"),
        "nothing is sent for the default account: {requests:?}"
    );
    assert!(
        requests
            .iter()
            .any(|r| r.method == "POST" && r.body["metadata"]["name"] == "web-aws-sa"),
        "the plugin's own account is still created: {requests:?}"
    );
    assert_eq!(row_count(&state).await, 1, "resource recorded");
}

/// A raw `default` ServiceAccount in `kubernetes_resources` is refused too, in
/// any namespace, before anything reaches the cluster.
#[tokio::test]
async fn a_raw_default_service_account_is_refused_in_any_namespace() {
    let fake = serviceaccount_cluster(&["default"], &[]);
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        dir.path(),
        vec![aws(
            Behavior::output(
                r#"{"state":{"A":"1"},"kubernetes_resources":[
                    {"apiVersion":"v1","kind":"ServiceAccount","metadata":{"name":"default",
                      "namespace":"shop",
                      "annotations":{"eks.amazonaws.com/role-arn":"arn:aws:iam::123456789012:role/shop-web"}}},
                    {"apiVersion":"v1","kind":"ServiceAccount","metadata":{"name":"default",
                      "namespace":"kube-system",
                      "annotations":{"eks.amazonaws.com/role-arn":"arn:aws:iam::123456789012:role/shop-web"}}}]}"#,
            ),
            Behavior::output("{}"),
        )],
        Some(fake.client()),
    )
    .await;
    crate::db::ensure_application(&state.db, "shop", "web")
        .await
        .unwrap();

    let (status, Json(resource)) = provision(State(state.clone()), path(), None).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        resource.plugin_events.len(),
        2,
        "{:?}",
        resource.plugin_events
    );
    for (report, namespace) in resource.plugin_events.iter().zip(["shop", "kube-system"]) {
        assert_eq!(report.plugin, "aws");
        assert_eq!(report.event.severity, EventSeverity::Error);
        assert_eq!(report.event.code, codes::POLICY_REJECTED);
        assert!(
            report
                .event
                .message
                .contains(&format!("in namespace {namespace}")),
            "{}",
            report.event.message
        );
        let object = report.event.object.as_ref().expect("names the account");
        assert_eq!(
            (object.kind.as_str(), object.name.as_str()),
            ("ServiceAccount", "default")
        );
    }
    let requests = fake.requests();
    assert!(
        !requests.iter().any(|r| r.path.contains("serviceaccounts")),
        "nothing is sent for either account: {requests:?}"
    );
    assert_eq!(row_count(&state).await, 1, "resource recorded");
}

/// deckwatch's ServiceAccount helper refuses `default` itself, so no caller can
/// put a plugin's role on it.
#[tokio::test]
async fn ensure_service_account_refuses_the_default_service_account() {
    let fake = serviceaccount_cluster(&["default"], &[]);
    let result = crate::handlers::serviceaccounts::ensure_service_account(
        &fake.client(),
        "shop",
        "default",
        "arn:aws:iam::123456789012:role/shop-web",
    )
    .await;
    assert!(result.is_err(), "{result:?}");
    assert!(fake.requests().is_empty(), "{:?}", fake.requests());
}
