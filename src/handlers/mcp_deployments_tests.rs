use super::*;
use serde_json::json;

/// The Deployment of an update's dry run: one container, which the update
/// patch below targets.
fn before() -> Deployment {
    serde_json::from_value(json!({
        "metadata": {
            "name": "web", "namespace": "shop", "resourceVersion": "7",
            "annotations": { "team": "shop" },
        },
        "spec": {
            "selector": { "matchLabels": { "app": "web" } },
            "template": { "spec": {
                "containers": [{
                    "name": "web", "image": "nginx:1.28",
                    "env": [{ "name": "MODE", "value": "prod" }],
                }],
                "volumes": [{ "name": "config", "configMap": { "name": "web" } }],
            } },
        },
    }))
    .unwrap()
}

/// `before` after a plugin step that added one of everything.
fn after() -> Deployment {
    serde_json::from_value(json!({
        "metadata": {
            "name": "web", "namespace": "shop", "resourceVersion": "7",
            "annotations": {
                "team": "shop",
                "deckwatch.plugin-env/vault": "VAULT_ADDR",
                "deckwatch.plugin-sidecar/vault": "agent",
            },
        },
        "spec": {
            "selector": { "matchLabels": { "app": "web" } },
            "template": { "spec": {
                "serviceAccountName": "web-identity",
                "containers": [
                    {
                        "name": "web", "image": "nginx:1.28",
                        "env": [
                            { "name": "MODE", "value": "prod" },
                            { "name": "VAULT_ADDR", "value": "https://vault.example.com" },
                        ],
                        "volumeMounts": [{ "name": "shared", "mountPath": "/shared" }],
                    },
                    { "name": "agent", "image": "registry.example.com/agent:1" },
                ],
                "initContainers": [{ "name": "setup", "image": "registry.example.com/setup:1" }],
                "volumes": [
                    { "name": "config", "configMap": { "name": "web" } },
                    { "name": "shared", "emptyDir": {} },
                ],
            } },
        },
    }))
    .unwrap()
}

/// mcp-k8s's patch for `update_deployment` with an image, as it sends it.
fn mcp_k8s_patch() -> Value {
    json!({
        "metadata": { "resourceVersion": "7" },
        "spec": { "template": { "spec": {
            "containers": [{ "name": "web", "image": "nginx:1.28" }],
        } } },
    })
}

#[test]
fn the_plugins_changes_join_mcp_k8s_patch() {
    let mut patch = mcp_k8s_patch();
    PluginChanges::between(&before(), &after())
        .unwrap()
        .add_to(&mut patch)
        .unwrap();
    assert_eq!(
        patch,
        json!({
            "metadata": {
                "resourceVersion": "7",
                "annotations": {
                    "deckwatch.plugin-env/vault": "VAULT_ADDR",
                    "deckwatch.plugin-sidecar/vault": "agent",
                },
            },
            "spec": { "template": { "spec": {
                "serviceAccountName": "web-identity",
                "containers": [
                    // One entry per container: the first container's
                    // additions go into mcp-k8s's entry for it.
                    {
                        "name": "web", "image": "nginx:1.28",
                        "env": [{ "name": "VAULT_ADDR", "value": "https://vault.example.com" }],
                        "volumeMounts": [{ "name": "shared", "mountPath": "/shared" }],
                    },
                    { "name": "agent", "image": "registry.example.com/agent:1" },
                ],
                "initContainers": [{ "name": "setup", "image": "registry.example.com/setup:1" }],
                "volumes": [{ "name": "shared", "emptyDir": {} }],
            } } },
        })
    );
}

/// A patch that doesn't touch the first container (a replica count) gets
/// an entry for it.
#[test]
fn a_patch_without_the_first_container_gets_an_entry_for_it() {
    let mut patch = json!({ "spec": { "replicas": 3 } });
    PluginChanges::between(&before(), &after())
        .unwrap()
        .add_to(&mut patch)
        .unwrap();
    assert_eq!(patch["spec"]["replicas"], 3);
    let containers = &patch["spec"]["template"]["spec"]["containers"];
    assert_eq!(containers[0]["name"], "web");
    assert_eq!(containers[0]["env"][0]["name"], "VAULT_ADDR");
    assert!(containers[0].get("image").is_none(), "{containers}");
    assert_eq!(containers[1]["name"], "agent");
}

/// Only what changed goes into the patch: no empty lists, nothing for a
/// plugin step that only annotated.
#[test]
fn only_what_the_plugins_added_goes_into_the_patch() {
    let mut annotated = before();
    annotated
        .metadata
        .annotations
        .as_mut()
        .unwrap()
        .insert("deckwatch.plugin-sa/vault".into(), "web-identity".into());
    let mut patch = mcp_k8s_patch();
    PluginChanges::between(&before(), &annotated)
        .unwrap()
        .add_to(&mut patch)
        .unwrap();
    let mut expected = mcp_k8s_patch();
    expected["metadata"]["annotations"] = json!({ "deckwatch.plugin-sa/vault": "web-identity" });
    assert_eq!(patch, expected);

    let mut patch = mcp_k8s_patch();
    PluginChanges::between(&before(), &before())
        .unwrap()
        .add_to(&mut patch)
        .unwrap();
    assert_eq!(patch, mcp_k8s_patch());
}

/// A change that isn't an addition can't be sent as an addition to the
/// patch, so the update refuses instead of writing something else.
#[test]
fn a_change_that_is_not_an_addition_is_refused() {
    let mut changed = after();
    let pod = changed
        .spec
        .as_mut()
        .and_then(|s| s.template.spec.as_mut())
        .unwrap();
    pod.containers[0].image = Some("nginx:9".into());
    let e = PluginChanges::between(&before(), &changed).unwrap_err();
    assert!(e.contains("can't send as a patch"), "{e}");

    let mut relabelled = before();
    relabelled.metadata.labels = Some(BTreeMap::from([("tier".into(), "web".into())]));
    assert!(PluginChanges::between(&before(), &relabelled).is_err());

    let mut removed = before();
    removed
        .spec
        .as_mut()
        .and_then(|s| s.template.spec.as_mut())
        .unwrap()
        .containers[0]
        .env = None;
    assert!(PluginChanges::between(&before(), &removed).is_err());
}

/// A patch merges volume mounts by path: a plugin's second mount at a path
/// the container already mounts would replace the first, where the REST API
/// would be refused. The update is refused instead.
#[test]
fn a_second_mount_at_the_same_path_is_refused() {
    let mut before = before();
    let first = &mut before
        .spec
        .as_mut()
        .and_then(|s| s.template.spec.as_mut())
        .unwrap()
        .containers[0];
    first.volume_mounts = Some(vec![VolumeMount {
        name: "data".into(),
        mount_path: "/shared".into(),
        ..Default::default()
    }]);
    let mut after = before.clone();
    after
        .spec
        .as_mut()
        .and_then(|s| s.template.spec.as_mut())
        .unwrap()
        .containers[0]
        .volume_mounts
        .as_mut()
        .unwrap()
        .push(VolumeMount {
            name: "shared".into(),
            mount_path: "/shared".into(),
            ..Default::default()
        });
    let e = PluginChanges::between(&before, &after).unwrap_err();
    assert!(e.contains("same path in container web"), "{e}");
}

/// The patch has to be objects where the changes go; deckwatch errs rather
/// than overwrite something it doesn't understand.
#[test]
fn a_patch_of_an_unexpected_shape_is_an_error() {
    let mut patch = json!({ "spec": { "template": "nope" } });
    let e = PluginChanges::between(&before(), &after())
        .unwrap()
        .add_to(&mut patch)
        .unwrap_err();
    assert!(e.contains("template"), "{e}");
}

/// The summary has mcp-k8s's shape.
#[test]
fn the_summary_is_mcp_k8s() {
    let deployment: Deployment = serde_json::from_value(json!({
        "metadata": {
            "name": "web", "namespace": "shop", "labels": { "app": "web" },
            "creationTimestamp": "2026-12-01T10:00:00Z",
        },
        "spec": {
            "replicas": 2,
            "selector": { "matchLabels": { "app": "web" } },
            "template": { "spec": { "containers": [{ "name": "web", "image": "nginx:1.28" }] } },
        },
        "status": { "readyReplicas": 1, "availableReplicas": 1, "updatedReplicas": 2 },
    }))
    .unwrap();
    let summary: Value = serde_json::from_str(&summary(&deployment).unwrap()).unwrap();
    assert_eq!(
        summary,
        json!({
            "name": "web", "namespace": "shop", "image": "nginx:1.28",
            "replicas": { "desired": 2, "ready": 1, "available": 1, "updated": 2 },
            "created_at": "2026-12-01T10:00:00Z",
            "labels": { "app": "web" },
        })
    );
}
