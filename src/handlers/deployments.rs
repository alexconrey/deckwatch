use std::collections::BTreeMap;

use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use k8s_openapi::api::apps::v1::{Deployment, DeploymentSpec};
use k8s_openapi::api::core::v1::{
    Affinity, ConfigMapEnvSource, Container, ContainerPort, EnvFromSource, EnvVar, ExecAction,
    HTTPGetAction, NodeAffinity, NodeSelector, NodeSelectorRequirement, NodeSelectorTerm,
    PreferredSchedulingTerm, Probe, ResourceRequirements, SecretEnvSource, TCPSocketAction,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::api::{ListParams, Patch, PatchParams, PostParams};
use serde::Deserialize;

use crate::audit;
use crate::error::AppError;
use crate::kube_ext::{
    deployment_detail, deployment_summary, ingress_summary, pod_summary, DeploymentDetail,
    DeploymentSummary, IngressSummary, PodSummary,
};
use crate::metrics::K8sTimer;
use crate::state::AppState;

#[derive(Deserialize)]
pub struct ListQuery {
    pub label_selector: Option<String>,
}

#[derive(serde::Serialize)]
pub struct DeploymentListResponse {
    pub deployments: Vec<DeploymentSummary>,
}

#[derive(serde::Serialize, Debug)]
pub struct DeploymentDetailResponse {
    #[serde(flatten)]
    pub detail: DeploymentDetail,
    pub pods: Vec<PodSummary>,
    pub ingresses: Vec<IngressSummary>,
}

/// Response of deployment create and update: the deployment, plus what the
/// plugins that ran on it reported (warnings included, even on success).
#[derive(serde::Serialize, Debug)]
pub struct DeploymentWriteResponse {
    #[serde(flatten)]
    pub deployment: DeploymentDetailResponse,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub plugin_events: Vec<crate::plugin_events::PluginEventReport>,
}

/// The application a Deployment belongs to (`deckwatch.io/application`), or
/// "" when it isn't part of one.
fn application_of(labels: Option<&BTreeMap<String, String>>) -> String {
    labels
        .and_then(|l| l.get("deckwatch.io/application"))
        .cloned()
        .unwrap_or_default()
}

#[derive(Deserialize)]
pub struct CreateDeploymentRequest {
    pub name: String,
    pub image: String,
    pub replicas: Option<i32>,
    // Backward compat: older clients send a single `port`; newer clients send
    // `ports`. Both are accepted; `ports` wins if both are present.
    pub port: Option<i32>,
    pub ports: Option<Vec<PortInput>>,
    pub env: Option<Vec<EnvVarInput>>,
    pub env_from: Option<Vec<EnvFromInput>>,
    pub labels: Option<BTreeMap<String, String>>,
    /// The Deployment's own annotations (`metadata.annotations`), which
    /// plugins read to decide whether to act. They are set before the
    /// plugins run, so an opt-in annotation takes effect in this create.
    /// Deckwatch's bookkeeping annotations are refused (`new_annotations`).
    pub annotations: Option<BTreeMap<String, String>>,
    pub command: Option<Vec<String>>,
    pub args: Option<Vec<String>>,
    pub resource_limits: Option<ResourceSpec>,
    pub resource_requests: Option<ResourceSpec>,
    pub liveness_probe: Option<ProbeInput>,
    pub readiness_probe: Option<ProbeInput>,
    pub startup_probe: Option<ProbeInput>,
}

#[derive(Deserialize)]
pub struct UpdateDeploymentRequest {
    pub image: Option<String>,
    pub replicas: Option<i32>,
    pub port: Option<i32>,
    pub ports: Option<Vec<PortInput>>,
    pub env: Option<Vec<EnvVarInput>>,
    pub env_from: Option<Vec<EnvFromInput>>,
    pub command: Option<Vec<String>>,
    pub args: Option<Vec<String>>,
    pub resource_limits: Option<ResourceSpec>,
    pub resource_requests: Option<ResourceSpec>,
    pub liveness_probe: Option<ProbeInput>,
    pub readiness_probe: Option<ProbeInput>,
    pub startup_probe: Option<ProbeInput>,
    /// Changes to the Deployment's own annotations (`metadata.annotations`),
    /// which plugins read: a key with a value is added or replaced, a key
    /// with `null` is removed, and keys left out are kept
    /// (`merge_annotations`). Applied before the plugins run, in the same
    /// write. Not the pod template's: that's `pod_annotations`.
    pub annotations: Option<BTreeMap<String, Option<String>>>,
    /// Pod template labels. `Some(map)` replaces the full label set;
    /// `None` leaves existing labels untouched. Send `Some({})` to clear.
    pub pod_labels: Option<BTreeMap<String, String>>,
    /// Pod template annotations (`spec.template.metadata.annotations`), not
    /// the Deployment's own (`annotations`), so plugins don't read them.
    /// Same semantics as `pod_labels`.
    pub pod_annotations: Option<BTreeMap<String, String>>,
    /// Simple key=value node selector. `Some(map)` replaces; `None` = no-op;
    /// `Some({})` clears the node selector entirely.
    pub node_selector: Option<BTreeMap<String, String>>,
    /// Node affinity rules. `Some` replaces the entire node affinity block;
    /// `None` leaves it untouched. To clear, send `Some` with empty vecs.
    pub node_affinity: Option<NodeAffinityInput>,
}

/// A single label-selector requirement used in node affinity expressions.
#[derive(Deserialize)]
pub struct NodeSelectorRequirementInput {
    pub key: String,
    /// One of: `In`, `NotIn`, `Exists`, `DoesNotExist`.
    pub operator: String,
    #[serde(default)]
    pub values: Vec<String>,
}

/// One term in a node selector — all requirements in the term must match.
#[derive(Deserialize)]
pub struct NodeSelectorTermInput {
    pub match_expressions: Vec<NodeSelectorRequirementInput>,
}

/// A weighted preferred-scheduling term.
#[derive(Deserialize)]
pub struct PreferredNodeTermInput {
    /// Scheduling preference weight, 1–100.
    pub weight: i32,
    pub match_expressions: Vec<NodeSelectorRequirementInput>,
}

/// Node affinity configuration. Both fields default to empty (no-op removal
/// of the respective block when empty).
#[derive(Deserialize, Default)]
pub struct NodeAffinityInput {
    /// `requiredDuringSchedulingIgnoredDuringExecution` terms.
    #[serde(default)]
    pub required: Vec<NodeSelectorTermInput>,
    /// `preferredDuringSchedulingIgnoredDuringExecution` terms.
    #[serde(default)]
    pub preferred: Vec<PreferredNodeTermInput>,
}

#[derive(Deserialize)]
pub struct PortInput {
    pub port: i32,
    pub name: Option<String>,
    pub protocol: Option<String>,
}

#[derive(Deserialize)]
pub struct EnvVarInput {
    pub name: String,
    pub value: String,
}

#[derive(Deserialize)]
pub struct EnvFromInput {
    pub secret_ref: Option<String>,
    pub config_map_ref: Option<String>,
}

#[derive(Deserialize)]
pub struct ResourceSpec {
    pub cpu: Option<String>,
    pub memory: Option<String>,
}

#[derive(Deserialize)]
pub struct ProbeInput {
    pub probe_type: String,
    pub path: Option<String>,
    pub port: Option<i32>,
    pub command: Option<Vec<String>>,
    pub initial_delay_seconds: Option<i32>,
    pub period_seconds: Option<i32>,
    pub timeout_seconds: Option<i32>,
    pub failure_threshold: Option<i32>,
    pub success_threshold: Option<i32>,
}

#[derive(Deserialize)]
pub struct ScaleRequest {
    pub replicas: i32,
}

pub async fn list(
    State(state): State<AppState>,
    Path(ns): Path<String>,
    Query(query): Query<ListQuery>,
) -> Result<Json<DeploymentListResponse>, AppError> {
    let api = state.deployments_api(&ns)?;
    let mut lp = ListParams::default();
    if let Some(selector) = query.label_selector {
        lp = lp.labels(&selector);
    }
    let t = K8sTimer::new("deployments", "list");
    let deps = api.list(&lp).await;
    t.finish(deps.is_ok());
    let deps = deps?;
    let deployments = deps.iter().map(deployment_summary).collect();
    Ok(Json(DeploymentListResponse { deployments }))
}

pub async fn get(
    State(state): State<AppState>,
    Path((ns, name)): Path<(String, String)>,
) -> Result<Json<DeploymentDetailResponse>, AppError> {
    let dep_api = state.deployments_api(&ns)?;
    let t = K8sTimer::new("deployments", "get");
    let dep = dep_api.get(&name).await;
    t.finish(dep.is_ok());
    let dep = dep?;
    let detail = deployment_detail(&dep);

    let pods = list_pods_for_deployment(&state, &ns, &dep).await?;
    let ingresses = list_ingresses_for_service(&state, &ns, &name).await?;

    Ok(Json(DeploymentDetailResponse {
        detail,
        pods,
        ingresses,
    }))
}

pub async fn get_yaml(
    State(state): State<AppState>,
    Path((ns, name)): Path<(String, String)>,
) -> Result<Response, AppError> {
    let api = state.deployments_api(&ns)?;
    let t = K8sTimer::new("deployments", "get");
    let dep = api.get(&name).await;
    t.finish(dep.is_ok());
    let dep = dep?;
    let yaml = serde_yaml::to_string(&dep).map_err(|e| {
        AppError::BadRequest(format!("failed to serialize deployment as YAML: {e}"))
    })?;
    Ok(([(header::CONTENT_TYPE, "text/yaml; charset=utf-8")], yaml).into_response())
}

pub async fn update_yaml(
    State(state): State<AppState>,
    Path((ns, name)): Path<(String, String)>,
    body: String,
) -> Result<Json<DeploymentDetailResponse>, AppError> {
    let mut dep: Deployment = serde_yaml::from_str(&body).map_err(|e| {
        let friendly = if let Some(loc) = e.location() {
            format!(
                "YAML parse error at line {}, column {}: {}",
                loc.line(),
                loc.column(),
                e
            )
        } else {
            format!("invalid YAML: {e}")
        };
        AppError::BadRequest(friendly)
    })?;

    // Ensure the resource identity matches the URL path — refuse mismatches so users
    // don't accidentally rename or move a Deployment via the YAML editor.
    if let Some(meta_name) = dep.metadata.name.as_deref() {
        if meta_name != name {
            return Err(AppError::BadRequest(format!(
                "metadata.name '{meta_name}' does not match URL path '{name}'"
            )));
        }
    } else {
        dep.metadata.name = Some(name.clone());
    }
    if let Some(meta_ns) = dep.metadata.namespace.as_deref() {
        if meta_ns != ns {
            return Err(AppError::BadRequest(format!(
                "metadata.namespace '{meta_ns}' does not match URL path '{ns}'"
            )));
        }
    } else {
        dep.metadata.namespace = Some(ns.clone());
    }

    let api = state.deployments_api(&ns)?;

    // Preserve the current resourceVersion so replace() succeeds even if the client
    // stripped it from the YAML they were editing.
    if dep.metadata.resource_version.is_none() {
        let t = K8sTimer::new("deployments", "get");
        let existing = api.get(&name).await;
        t.finish(existing.is_ok());
        let existing = existing?;
        dep.metadata.resource_version = existing.metadata.resource_version;
    }

    let t = K8sTimer::new("deployments", "replace");
    let updated = api.replace(&name, &PostParams::default(), &dep).await;
    t.finish(updated.is_ok());
    let updated = updated?;
    let detail = deployment_detail(&updated);
    let pods = list_pods_for_deployment(&state, &ns, &updated).await?;
    let ingresses = list_ingresses_for_service(&state, &ns, &name).await?;

    Ok(Json(DeploymentDetailResponse {
        detail,
        pods,
        ingresses,
    }))
}

pub async fn create(
    State(state): State<AppState>,
    Path(ns): Path<String>,
    Json(req): Json<CreateDeploymentRequest>,
) -> Result<(StatusCode, Json<DeploymentWriteResponse>), AppError> {
    if req.name.is_empty() {
        return Err(AppError::BadRequest("name is required".to_string()));
    }
    if req.image.is_empty() {
        return Err(AppError::BadRequest("image is required".to_string()));
    }
    let annotations = new_annotations(req.annotations)?;

    let api = state.deployments_api(&ns)?;

    let mut labels = req.labels.unwrap_or_default();
    labels.insert("app".to_string(), req.name.clone());
    labels.insert(
        "app.kubernetes.io/managed-by".to_string(),
        "deckwatch".to_string(),
    );

    let env_vars: Option<Vec<EnvVar>> = req.env.map(|vars| {
        vars.into_iter()
            .map(|v| EnvVar {
                name: v.name,
                value: Some(v.value),
                ..Default::default()
            })
            .collect()
    });

    let env_from_sources: Option<Vec<EnvFromSource>> = req.env_from.map(|sources| {
        sources
            .into_iter()
            .filter_map(|ef| {
                if let Some(name) = ef.secret_ref {
                    Some(EnvFromSource {
                        secret_ref: Some(SecretEnvSource {
                            name,
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                } else {
                    ef.config_map_ref.map(|name| EnvFromSource {
                        config_map_ref: Some(ConfigMapEnvSource {
                            name,
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                }
            })
            .collect()
    });

    let ports = resolve_ports(req.port, req.ports);

    let resources = build_resources(req.resource_requests, req.resource_limits);

    let container = Container {
        name: req.name.clone(),
        image: Some(req.image),
        ports,
        env: env_vars,
        env_from: env_from_sources,
        command: req.command,
        args: req.args,
        resources,
        liveness_probe: req.liveness_probe.map(build_probe),
        readiness_probe: req.readiness_probe.map(build_probe),
        startup_probe: req.startup_probe.map(build_probe),
        ..Default::default()
    };

    // The plugins read the annotations, so they're set before the plugins run.
    let mut deployment = Deployment {
        metadata: ObjectMeta {
            name: Some(req.name.clone()),
            namespace: Some(ns.clone()),
            labels: Some(labels.clone()),
            annotations,
            ..Default::default()
        },
        spec: Some(DeploymentSpec {
            replicas: Some(req.replicas.unwrap_or(1)),
            selector: LabelSelector {
                match_labels: Some(BTreeMap::from([("app".to_string(), req.name.clone())])),
                ..Default::default()
            },
            template: k8s_openapi::api::core::v1::PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(labels),
                    ..Default::default()
                }),
                spec: Some(k8s_openapi::api::core::v1::PodSpec {
                    containers: vec![container],
                    ..Default::default()
                }),
            },
            ..Default::default()
        }),
        ..Default::default()
    };

    let plugins = run_plugins(
        &state,
        &ns,
        &mut deployment,
        crate::plugins::Trigger::DeploymentCreate,
    )
    .await;
    let plugin_events = plugins.events();

    let t = K8sTimer::new("deployments", "create");
    let created = api.create(&PostParams::default(), &deployment).await;
    t.finish(created.is_ok());
    let created = created?;
    plugins.written(&state, &ns, &created);
    let detail = deployment_detail(&created);

    if let Err(e) = audit::log_action(
        &state.db,
        "create",
        "deployment",
        &req.name,
        &ns,
        &format!("created deployment with image {}", detail.image),
        "",
    )
    .await
    {
        tracing::warn!(error = %e, "failed to write audit log");
    }

    Ok((
        StatusCode::CREATED,
        Json(DeploymentWriteResponse {
            deployment: DeploymentDetailResponse {
                detail,
                pods: vec![],
                ingresses: vec![],
            },
            plugin_events,
        }),
    ))
}

/// Record each plugin's `apply()` outcome as the status of its `apply` row
/// for the Deployment's application, once the Deployment exists (its
/// Kubernetes Events need its UID). A Deployment outside any application
/// has no status row (its events still reach the response and the logs).
fn report_apply_status(
    state: &AppState,
    ns: &str,
    application: &str,
    deployment: &Deployment,
    report: &crate::plugins::PluginApplyReport,
) {
    if application.is_empty() {
        return;
    }
    let application_id = format!("{ns}/{application}");
    let target = crate::plugin_k8s_events::WorkloadRef::of_deployment(deployment);
    for outcome in &report.outcomes {
        let mut update = outcome.status_update(crate::plugin_status::StatusKey::apply(
            &application_id,
            &outcome.plugin,
        ));
        update.targets = target.iter().cloned().collect();
        state.plugin_telemetry.report(update);
    }
}

/// Apply the Kubernetes objects and ServiceAccounts plugins asked for, after
/// the Deployment is committed, without holding up the response. A failed
/// apply is added to the plugin's status for the application.
fn spawn_plugin_followups(
    state: &AppState,
    ns: &str,
    application: &str,
    report: crate::plugins::PluginApplyReport,
) {
    if report.kubernetes_resources.is_empty() && report.wanted_service_accounts.is_empty() {
        return;
    }
    let kube_client = state.kube_client.clone();
    let telemetry = state.plugin_telemetry.clone();
    let ns = ns.to_string();
    let application_id = (!application.is_empty()).then(|| format!("{ns}/{application}"));
    tokio::spawn(async move {
        // ServiceAccounts first: the objects may run as one.
        let mut failures = crate::plugins::apply_plugin_service_accounts(
            &report.wanted_service_accounts,
            &ns,
            &kube_client,
            &telemetry,
        )
        .await;
        failures.extend(
            crate::plugins::apply_kubernetes_resources(
                &report.kubernetes_resources,
                &kube_client,
                &telemetry,
            )
            .await,
        );
        if let Some(application_id) = application_id {
            for update in crate::plugin_status::failures_by_plugin(&application_id, failures) {
                telemetry.report(update);
            }
        }
    });
}

pub async fn update(
    State(state): State<AppState>,
    Path((ns, name)): Path<(String, String)>,
    Json(req): Json<UpdateDeploymentRequest>,
) -> Result<Json<DeploymentWriteResponse>, AppError> {
    let api = state.deployments_api(&ns)?;
    let t = K8sTimer::new("deployments", "get");
    let existing = api.get(&name).await;
    t.finish(existing.is_ok());
    let existing = existing?;

    let mut dep = existing.clone();

    // The Deployment's own annotations, which the plugins below read.
    if let Some(changes) = req.annotations {
        merge_annotations(&mut dep, changes)?;
    }

    // Only overwrite container.ports when the caller explicitly said something
    // about ports — otherwise we'd wipe out ports set through the YAML editor.
    let ports_specified = req.port.is_some() || req.ports.is_some();
    let resolved_ports = if ports_specified {
        resolve_ports(req.port, req.ports)
    } else {
        None
    };

    if let Some(spec) = dep.spec.as_mut() {
        if let Some(replicas) = req.replicas {
            spec.replicas = Some(replicas);
        }

        if let Some(pod_spec) = spec.template.spec.as_mut() {
            if let Some(container) = pod_spec.containers.first_mut() {
                if let Some(image) = req.image {
                    container.image = Some(image);
                }
                if let Some(env) = req.env {
                    container.env = Some(
                        env.into_iter()
                            .map(|v| EnvVar {
                                name: v.name,
                                value: Some(v.value),
                                ..Default::default()
                            })
                            .collect(),
                    );
                }
                if let Some(env_from) = req.env_from {
                    container.env_from = Some(
                        env_from
                            .into_iter()
                            .filter_map(|ef| {
                                if let Some(name) = ef.secret_ref {
                                    Some(EnvFromSource {
                                        secret_ref: Some(SecretEnvSource {
                                            name,
                                            ..Default::default()
                                        }),
                                        ..Default::default()
                                    })
                                } else {
                                    ef.config_map_ref.map(|name| EnvFromSource {
                                        config_map_ref: Some(ConfigMapEnvSource {
                                            name,
                                            ..Default::default()
                                        }),
                                        ..Default::default()
                                    })
                                }
                            })
                            .collect(),
                    );
                }
                if let Some(command) = req.command {
                    container.command = Some(command);
                }
                if let Some(args) = req.args {
                    container.args = Some(args);
                }
                if ports_specified {
                    container.ports = resolved_ports;
                }
                // Like ports: an update that leaves both out, such as one of
                // only annotations or pod labels, keeps the resources. Send
                // empty ones to clear them.
                if req.resource_requests.is_some() || req.resource_limits.is_some() {
                    container.resources =
                        build_resources(req.resource_requests, req.resource_limits);
                }
                if let Some(probe) = req.liveness_probe {
                    container.liveness_probe = Some(build_probe(probe));
                }
                if let Some(probe) = req.readiness_probe {
                    container.readiness_probe = Some(build_probe(probe));
                }
                if let Some(probe) = req.startup_probe {
                    container.startup_probe = Some(build_probe(probe));
                }
            }
        }
    }

    // Pod template labels, annotations, node selector, and node affinity.
    if req.pod_labels.is_some()
        || req.pod_annotations.is_some()
        || req.node_selector.is_some()
        || req.node_affinity.is_some()
    {
        if let Some(spec) = dep.spec.as_mut() {
            let tmpl_meta = spec.template.metadata.get_or_insert_with(Default::default);
            if let Some(labels) = req.pod_labels {
                tmpl_meta.labels = if labels.is_empty() {
                    None
                } else {
                    Some(labels)
                };
            }
            if let Some(anns) = req.pod_annotations {
                tmpl_meta.annotations = if anns.is_empty() { None } else { Some(anns) };
            }
            if let Some(pod_spec) = spec.template.spec.as_mut() {
                if let Some(ns_map) = req.node_selector {
                    pod_spec.node_selector = if ns_map.is_empty() {
                        None
                    } else {
                        Some(ns_map)
                    };
                }
                if let Some(na) = req.node_affinity {
                    pod_spec.affinity = build_node_affinity(na);
                }
            }
        }
    }

    // Plugins run after the user's edits.
    let plugins = run_plugins(
        &state,
        &ns,
        &mut dep,
        crate::plugins::Trigger::DeploymentUpdate,
    )
    .await;
    let plugin_events = plugins.events();

    let t = K8sTimer::new("deployments", "replace");
    let updated = api.replace(&name, &PostParams::default(), &dep).await;
    t.finish(updated.is_ok());
    let updated = updated?;
    plugins.written(&state, &ns, &updated);

    let detail = deployment_detail(&updated);
    let pods = list_pods_for_deployment(&state, &ns, &updated).await?;
    let ingresses = list_ingresses_for_service(&state, &ns, &name).await?;

    if let Err(e) = audit::log_action(
        &state.db,
        "update",
        "deployment",
        &name,
        &ns,
        &format!("updated deployment (image: {})", detail.image),
        "",
    )
    .await
    {
        tracing::warn!(error = %e, "failed to write audit log");
    }

    Ok(Json(DeploymentWriteResponse {
        deployment: DeploymentDetailResponse {
            detail,
            pods,
            ingresses,
        },
        plugin_events,
    }))
}

/// Prefixes of the annotations the plugin step ([`run_plugins`]) writes on a
/// Deployment, followed by a plugin's name, to record what that plugin's
/// `apply()` added: its env vars, its sidecars and its ServiceAccount.
const BOOKKEEPING_ANNOTATION_PREFIXES: [&str; 3] = [
    crate::plugins::PLUGIN_ENV_ANNOTATION_PREFIX,
    crate::plugins::PLUGIN_SIDECAR_ANNOTATION_PREFIX,
    crate::plugins::PLUGIN_SA_ANNOTATION_PREFIX,
];

/// Annotations deckwatch's reconcilers write on the workloads they patch, and
/// read back to know what they may remove.
const BOOKKEEPING_ANNOTATIONS: [&str; 2] = [
    // The database whose plugin reconciler applied an application's
    // provisioned resources: the sweep releases fields only from workloads
    // that carry its own database's id.
    crate::watcher::PLUGIN_FIELDS_OWNER_ANNOTATION,
    // What OpenTelemetry injection set, which is what turning it off removes.
    crate::otel_inject::RECORD_ANNOTATION,
];

/// Whether `key` is an annotation deckwatch writes on Deployments to keep
/// track of what it did. Plugins' own keys never are, even under the same
/// domains (`deckwatch.io/otel`, `example.deckwatch.io/enabled`).
pub(crate) fn is_bookkeeping_annotation(key: &str) -> bool {
    BOOKKEEPING_ANNOTATION_PREFIXES
        .iter()
        .any(|prefix| key.starts_with(prefix))
        || BOOKKEEPING_ANNOTATIONS.contains(&key)
}

/// Deckwatch's bookkeeping annotations, for descriptions:
/// `deckwatch.plugin-env/<plugin>, …, observability.deckwatch.io/otel-env`.
pub(crate) fn bookkeeping_annotations_list() -> String {
    BOOKKEEPING_ANNOTATION_PREFIXES
        .iter()
        .map(|prefix| format!("{prefix}<plugin>"))
        .chain(BOOKKEEPING_ANNOTATIONS.iter().map(|key| key.to_string()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Refuse a request that would change any of `keys` that is one of
/// deckwatch's bookkeeping annotations: the error, naming them all. The one
/// check for the Deployment's annotations from the REST API and MCP
/// (`create_deployment`'s and `update_deployment`'s `annotations`).
pub(crate) fn check_bookkeeping<'a>(keys: impl IntoIterator<Item = &'a str>) -> Result<(), String> {
    let refused: Vec<&str> = keys
        .into_iter()
        .filter(|key| is_bookkeeping_annotation(key))
        .collect();
    match refused.as_slice() {
        [] => Ok(()),
        [key] => Err(format!(
            "annotation {key} is deckwatch's own bookkeeping (it records what plugins and \
             deckwatch's reconcilers changed) and can't be changed here; leave it out of \
             `annotations`"
        )),
        keys => Err(format!(
            "annotations {} are deckwatch's own bookkeeping (they record what plugins and \
             deckwatch's reconcilers changed) and can't be changed here; leave them out of \
             `annotations`",
            keys.join(", ")
        )),
    }
}

/// [`check_bookkeeping`] for changes to the annotations `current`: a key
/// given a value it doesn't have, or `None` (removed) while it has one, is
/// changed. Naming one with the value it already has isn't a change, so a
/// client can send back the annotations it read.
pub(crate) fn check_bookkeeping_changes<'a>(
    current: Option<&BTreeMap<String, String>>,
    changes: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
) -> Result<(), String> {
    check_bookkeeping(
        changes
            .into_iter()
            .filter(|(key, value)| current.and_then(|a| a.get(*key)).map(String::as_str) != *value)
            .map(|(key, _)| key),
    )
}

/// A new Deployment's annotations, from a create's `annotations` (`None` for
/// none). Deckwatch's bookkeeping annotations are refused (400).
pub(crate) fn new_annotations(
    annotations: Option<BTreeMap<String, String>>,
) -> Result<Option<BTreeMap<String, String>>, AppError> {
    let annotations = annotations.unwrap_or_default();
    check_bookkeeping(annotations.keys().map(String::as_str)).map_err(AppError::BadRequest)?;
    Ok((!annotations.is_empty()).then_some(annotations))
}

/// Merge an update's `annotations` into the Deployment's own: a key with a
/// value is added or replaced, a key with `None` (JSON `null`) is removed,
/// and the keys `changes` leaves out are kept. A change to one of deckwatch's
/// bookkeeping annotations is refused (400), and nothing is changed
/// ([`check_bookkeeping_changes`]).
pub(crate) fn merge_annotations(
    deployment: &mut Deployment,
    changes: BTreeMap<String, Option<String>>,
) -> Result<(), AppError> {
    check_bookkeeping_changes(
        deployment.metadata.annotations.as_ref(),
        changes
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_deref())),
    )
    .map_err(AppError::BadRequest)?;
    if changes.is_empty() {
        return Ok(());
    }
    let annotations = deployment
        .metadata
        .annotations
        .get_or_insert_with(BTreeMap::new);
    for (key, value) in changes {
        match value {
            Some(value) => annotations.insert(key, value),
            None => annotations.remove(&key),
        };
    }
    if annotations.is_empty() {
        deployment.metadata.annotations = None;
    }
    Ok(())
}

/// What the plugin step did to a Deployment that is about to be written:
/// [`run_plugins`]'s result. Hand it the written Deployment with
/// [`PluginStep::written`].
#[must_use = "call written() once the Deployment is written"]
pub(crate) struct PluginStep {
    /// The Deployment's application (`deckwatch.io/application`), or "".
    application: String,
    report: crate::plugins::PluginApplyReport,
}

impl PluginStep {
    /// Every plugin's events, for the response.
    pub(crate) fn events(&self) -> Vec<crate::plugin_events::PluginEventReport> {
        self.report.reports()
    }

    /// The Deployment was written: record each plugin's `apply()` outcome as
    /// its status for the application, and apply the Kubernetes objects and
    /// ServiceAccounts the plugins asked for, in the background. Failures
    /// there are logged and reported as plugin events; they never undo the
    /// write.
    pub(crate) fn written(self, state: &AppState, ns: &str, deployment: &Deployment) {
        report_apply_status(state, ns, &self.application, deployment, &self.report);
        spawn_plugin_followups(state, ns, &self.application, self.report);
    }
}

/// The plugin step of every Deployment create and update deckwatch writes
/// itself: the REST create and update, MCP `create_deployment` and
/// `update_deployment`, and the starter Deployment of a new application.
/// Every loaded plugin's `apply()` runs on `deployment` before it is written,
/// and what the plugins return goes into it: env vars and volume mounts on
/// the first container, sidecars, init containers, volumes, the
/// ServiceAccount, and the annotations recording them. The plugins see the
/// Deployment's annotations and its pod template's labels.
///
/// Lists and maps the step creates but leaves empty are removed again, so a
/// Deployment no plugin changed is written exactly as it was built.
pub(crate) async fn run_plugins(
    state: &AppState,
    ns: &str,
    deployment: &mut Deployment,
    trigger: crate::plugins::Trigger,
) -> PluginStep {
    let application = application_of(deployment.metadata.labels.as_ref());
    // A snapshot, so the plugin list isn't locked while the plugins run.
    let plugins = state.plugins.read().await.clone();
    if plugins.is_empty() {
        return PluginStep {
            application,
            report: Default::default(),
        };
    }
    let name = deployment.metadata.name.clone().unwrap_or_default();
    let call = crate::plugins::PluginCall::new(&state.plugin_telemetry, trigger)
        .namespace(ns)
        .application(&application)
        .deployment(&name);
    let ctx = crate::plugins::PluginContext {
        namespace: ns.to_string(),
        deployment_name: name.clone(),
        annotations: deployment
            .metadata
            .annotations
            .clone()
            .unwrap_or_default()
            .into_iter()
            .collect(),
        labels: deployment
            .spec
            .as_ref()
            .and_then(|s| s.template.metadata.as_ref())
            .and_then(|m| m.labels.as_ref())
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect(),
        plugin_outputs: Default::default(),
        provisioned_resources: Default::default(),
        trace_context: None,
    };
    let had_annotations = deployment.metadata.annotations.is_some();
    let dep_annotations = deployment
        .metadata
        .annotations
        .get_or_insert_with(BTreeMap::new);
    let report = match deployment
        .spec
        .as_mut()
        .and_then(|spec| spec.template.spec.as_mut())
    {
        Some(pod_spec) => {
            let (had_volumes, had_init_containers) = (
                pod_spec.volumes.is_some(),
                pod_spec.init_containers.is_some(),
            );
            let report =
                crate::plugins::apply_plugins(&plugins, &ctx, pod_spec, dep_annotations, &call)
                    .await;
            drop_if_added_empty(&mut pod_spec.volumes, had_volumes);
            drop_if_added_empty(&mut pod_spec.init_containers, had_init_containers);
            report
        }
        None => Default::default(),
    };
    if !had_annotations
        && deployment
            .metadata
            .annotations
            .as_ref()
            .is_some_and(BTreeMap::is_empty)
    {
        deployment.metadata.annotations = None;
    }
    PluginStep {
        application,
        report,
    }
}

/// Unset `field` again if it was unset before and is still empty.
fn drop_if_added_empty<T>(field: &mut Option<Vec<T>>, was_set: bool) {
    if !was_set && field.as_ref().is_some_and(Vec::is_empty) {
        *field = None;
    }
}

pub async fn delete(
    State(state): State<AppState>,
    Path((ns, name)): Path<(String, String)>,
) -> Result<StatusCode, AppError> {
    let api = state.deployments_api(&ns)?;
    let t = K8sTimer::new("deployments", "delete");
    let res = api.delete(&name, &Default::default()).await;
    t.finish(res.is_ok());
    res?;

    if let Err(e) = audit::log_action(
        &state.db,
        "delete",
        "deployment",
        &name,
        &ns,
        "deleted deployment",
        "",
    )
    .await
    {
        tracing::warn!(error = %e, "failed to write audit log");
    }

    Ok(StatusCode::NO_CONTENT)
}

pub async fn restart(
    State(state): State<AppState>,
    Path((ns, name)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let api = state.deployments_api(&ns)?;
    let now = jiff::Timestamp::now().to_string();
    let patch = serde_json::json!({
        "spec": {
            "template": {
                "metadata": {
                    "annotations": {
                        "kubectl.kubernetes.io/restartedAt": now
                    }
                }
            }
        }
    });
    let t = K8sTimer::new("deployments", "patch");
    let res = api
        .patch(&name, &PatchParams::default(), &Patch::Strategic(patch))
        .await;
    t.finish(res.is_ok());
    res?;

    if let Err(e) = audit::log_action(
        &state.db,
        "restart",
        "deployment",
        &name,
        &ns,
        "initiated rolling restart",
        "",
    )
    .await
    {
        tracing::warn!(error = %e, "failed to write audit log");
    }

    Ok(Json(
        serde_json::json!({"message": "rolling restart initiated"}),
    ))
}

pub async fn scale(
    State(state): State<AppState>,
    Path((ns, name)): Path<(String, String)>,
    Json(req): Json<ScaleRequest>,
) -> Result<Json<DeploymentDetailResponse>, AppError> {
    let api = state.deployments_api(&ns)?;
    let patch = serde_json::json!({
        "spec": {
            "replicas": req.replicas
        }
    });
    let t = K8sTimer::new("deployments", "patch");
    let dep = api
        .patch(&name, &PatchParams::default(), &Patch::Merge(patch))
        .await;
    t.finish(dep.is_ok());
    let dep = dep?;
    let detail = deployment_detail(&dep);
    let pods = list_pods_for_deployment(&state, &ns, &dep).await?;
    let ingresses = list_ingresses_for_service(&state, &ns, &name).await?;

    if let Err(e) = audit::log_action(
        &state.db,
        "scale",
        "deployment",
        &name,
        &ns,
        &format!("scaled to {} replicas", req.replicas),
        "",
    )
    .await
    {
        tracing::warn!(error = %e, "failed to write audit log");
    }

    Ok(Json(DeploymentDetailResponse {
        detail,
        pods,
        ingresses,
    }))
}

async fn list_pods_for_deployment(
    state: &AppState,
    ns: &str,
    dep: &Deployment,
) -> Result<Vec<PodSummary>, AppError> {
    let pods_api = state.pods_api(ns)?;
    let selector = dep
        .spec
        .as_ref()
        .and_then(|s| s.selector.match_labels.as_ref())
        .map(|labels| {
            labels
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default();
    let lp = ListParams::default().labels(&selector);
    let t = K8sTimer::new("pods", "list");
    let pods = pods_api.list(&lp).await;
    t.finish(pods.is_ok());
    let pods = pods?;
    Ok(pods.iter().map(pod_summary).collect())
}

// Merge the legacy single-`port` field with the newer `ports` array into a
// single Vec<ContainerPort> for the k8s API. `ports` wins if both are given.
// Protocol values are uppercased because the k8s API rejects lowercase.
pub(crate) fn resolve_ports(
    legacy: Option<i32>,
    ports: Option<Vec<PortInput>>,
) -> Option<Vec<ContainerPort>> {
    let inputs = match (ports, legacy) {
        (Some(list), _) => list,
        (None, Some(p)) => vec![PortInput {
            port: p,
            name: None,
            protocol: None,
        }],
        (None, None) => return None,
    };

    if inputs.is_empty() {
        return None;
    }

    Some(
        inputs
            .into_iter()
            .map(|p| ContainerPort {
                container_port: p.port,
                name: p.name.filter(|s| !s.is_empty()),
                protocol: p
                    .protocol
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_uppercase()),
                ..Default::default()
            })
            .collect(),
    )
}

pub(crate) fn build_resources(
    requests: Option<ResourceSpec>,
    limits: Option<ResourceSpec>,
) -> Option<ResourceRequirements> {
    let req_map = requests.map(|r| {
        let mut m = BTreeMap::new();
        if let Some(cpu) = r.cpu {
            m.insert("cpu".to_string(), Quantity(cpu));
        }
        if let Some(memory) = r.memory {
            m.insert("memory".to_string(), Quantity(memory));
        }
        m
    });

    let lim_map = limits.map(|l| {
        let mut m = BTreeMap::new();
        if let Some(cpu) = l.cpu {
            m.insert("cpu".to_string(), Quantity(cpu));
        }
        if let Some(memory) = l.memory {
            m.insert("memory".to_string(), Quantity(memory));
        }
        m
    });

    if req_map.is_some() || lim_map.is_some() {
        Some(ResourceRequirements {
            requests: req_map,
            limits: lim_map,
            ..Default::default()
        })
    } else {
        None
    }
}

async fn list_ingresses_for_service(
    state: &AppState,
    ns: &str,
    service_name: &str,
) -> Result<Vec<IngressSummary>, AppError> {
    let ing_api = state.ingresses_api(ns)?;
    let t = K8sTimer::new("ingresses", "list");
    let all = ing_api.list(&ListParams::default()).await;
    t.finish(all.is_ok());
    let all = all?;
    let matching: Vec<IngressSummary> = all
        .iter()
        .filter(|ing| {
            ing.spec
                .as_ref()
                .and_then(|s| s.rules.as_ref())
                .map(|rules| {
                    rules.iter().any(|r| {
                        r.http
                            .as_ref()
                            .map(|http| {
                                http.paths.iter().any(|p| {
                                    p.backend
                                        .service
                                        .as_ref()
                                        .map(|s| s.name == service_name)
                                        .unwrap_or(false)
                                })
                            })
                            .unwrap_or(false)
                    })
                })
                .unwrap_or(false)
        })
        .map(ingress_summary)
        .collect();
    Ok(matching)
}

pub(crate) fn build_probe(input: ProbeInput) -> Probe {
    let mut probe = Probe {
        initial_delay_seconds: input.initial_delay_seconds,
        period_seconds: input.period_seconds,
        timeout_seconds: input.timeout_seconds,
        failure_threshold: input.failure_threshold,
        success_threshold: input.success_threshold,
        ..Default::default()
    };

    let port = input.port.unwrap_or(80);

    match input.probe_type.as_str() {
        "httpGet" => {
            probe.http_get = Some(HTTPGetAction {
                path: input.path,
                port: IntOrString::Int(port),
                ..Default::default()
            });
        }
        "tcpSocket" => {
            probe.tcp_socket = Some(TCPSocketAction {
                port: IntOrString::Int(port),
                ..Default::default()
            });
        }
        "exec" => {
            probe.exec = Some(ExecAction {
                command: input.command,
            });
        }
        _ => {}
    }

    probe
}

// ============================================================
// Probe update endpoint
// ============================================================

#[derive(Deserialize)]
pub struct UpdateProbesRequest {
    #[serde(default, deserialize_with = "deserialize_optional_field")]
    pub liveness_probe: Option<Option<ProbeInput>>,
    #[serde(default, deserialize_with = "deserialize_optional_field")]
    pub readiness_probe: Option<Option<ProbeInput>>,
    #[serde(default, deserialize_with = "deserialize_optional_field")]
    pub startup_probe: Option<Option<ProbeInput>>,
}

fn deserialize_optional_field<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<T>::deserialize(deserializer)?))
}

pub async fn update_probes(
    State(state): State<AppState>,
    Path((ns, name)): Path<(String, String)>,
    Json(req): Json<UpdateProbesRequest>,
) -> Result<Json<DeploymentDetailResponse>, AppError> {
    let api = state.deployments_api(&ns)?;
    let t = K8sTimer::new("deployments", "get");
    let existing = api.get(&name).await;
    t.finish(existing.is_ok());
    let existing = existing?;
    let container_name = existing
        .spec
        .as_ref()
        .and_then(|s| s.template.spec.as_ref())
        .and_then(|s| s.containers.first())
        .map(|c| c.name.clone())
        .ok_or_else(|| AppError::BadRequest("deployment has no primary container".to_string()))?;

    let mut container_patch = serde_json::json!({ "name": container_name });
    let obj = container_patch.as_object_mut().unwrap();
    if let Some(v) = req.liveness_probe {
        obj.insert(
            "livenessProbe".to_string(),
            match v {
                Some(p) => serde_json::to_value(build_probe(p))
                    .map_err(|e| AppError::BadRequest(e.to_string()))?,
                None => serde_json::Value::Null,
            },
        );
    }
    if let Some(v) = req.readiness_probe {
        obj.insert(
            "readinessProbe".to_string(),
            match v {
                Some(p) => serde_json::to_value(build_probe(p))
                    .map_err(|e| AppError::BadRequest(e.to_string()))?,
                None => serde_json::Value::Null,
            },
        );
    }
    if let Some(v) = req.startup_probe {
        obj.insert(
            "startupProbe".to_string(),
            match v {
                Some(p) => serde_json::to_value(build_probe(p))
                    .map_err(|e| AppError::BadRequest(e.to_string()))?,
                None => serde_json::Value::Null,
            },
        );
    }

    let patch = serde_json::json!({
        "spec": { "template": { "spec": { "containers": [container_patch] } } }
    });

    let t = K8sTimer::new("deployments", "patch");
    let updated = api
        .patch(&name, &PatchParams::default(), &Patch::Strategic(patch))
        .await;
    t.finish(updated.is_ok());
    let updated = updated?;
    let detail = deployment_detail(&updated);
    let pods = list_pods_for_deployment(&state, &ns, &updated).await?;
    let ingresses = list_ingresses_for_service(&state, &ns, &name).await?;
    Ok(Json(DeploymentDetailResponse {
        detail,
        pods,
        ingresses,
    }))
}

// ============================================================
// Custom sidecar container endpoints
// ============================================================

#[derive(Deserialize)]
pub struct AddContainerRequest {
    pub name: String,
    pub image: String,
    pub port: Option<i32>,
    pub env: Option<Vec<EnvVarInput>>,
    pub command: Option<Vec<String>>,
    pub args: Option<Vec<String>>,
    pub resource_limits: Option<ResourceSpec>,
    pub resource_requests: Option<ResourceSpec>,
}

pub async fn add_container(
    State(state): State<AppState>,
    Path((ns, name)): Path<(String, String)>,
    Json(req): Json<AddContainerRequest>,
) -> Result<(StatusCode, Json<DeploymentDetailResponse>), AppError> {
    if req.name.is_empty() {
        return Err(AppError::BadRequest(
            "container name is required".to_string(),
        ));
    }
    if req.image.is_empty() {
        return Err(AppError::BadRequest(
            "container image is required".to_string(),
        ));
    }
    let api = state.deployments_api(&ns)?;
    let t = K8sTimer::new("deployments", "get");
    let existing = api.get(&name).await;
    t.finish(existing.is_ok());
    let existing = existing?;
    let mut dep = existing.clone();
    let pod_spec = dep
        .spec
        .as_mut()
        .and_then(|s| s.template.spec.as_mut())
        .ok_or_else(|| AppError::BadRequest("deployment has no pod spec".to_string()))?;
    if pod_spec.containers.iter().any(|c| c.name == req.name) {
        return Err(AppError::BadRequest(format!(
            "container '{}' already exists",
            req.name
        )));
    }
    let env_vars: Option<Vec<EnvVar>> = req.env.map(|vars| {
        vars.into_iter()
            .map(|v| EnvVar {
                name: v.name,
                value: Some(v.value),
                ..Default::default()
            })
            .collect()
    });
    let ports: Option<Vec<ContainerPort>> = req.port.map(|p| {
        vec![ContainerPort {
            container_port: p,
            ..Default::default()
        }]
    });
    pod_spec.containers.push(Container {
        name: req.name,
        image: Some(req.image),
        ports,
        env: env_vars,
        command: req.command,
        args: req.args,
        resources: build_resources(req.resource_requests, req.resource_limits),
        ..Default::default()
    });
    let t = K8sTimer::new("deployments", "replace");
    let updated = api.replace(&name, &PostParams::default(), &dep).await;
    t.finish(updated.is_ok());
    let updated = updated?;
    let detail = deployment_detail(&updated);
    let pods = list_pods_for_deployment(&state, &ns, &updated).await?;
    let ingresses = list_ingresses_for_service(&state, &ns, &name).await?;
    Ok((
        StatusCode::CREATED,
        Json(DeploymentDetailResponse {
            detail,
            pods,
            ingresses,
        }),
    ))
}

pub async fn remove_container(
    State(state): State<AppState>,
    Path((ns, name, container_name)): Path<(String, String, String)>,
) -> Result<Json<DeploymentDetailResponse>, AppError> {
    let api = state.deployments_api(&ns)?;
    let t = K8sTimer::new("deployments", "get");
    let existing = api.get(&name).await;
    t.finish(existing.is_ok());
    let existing = existing?;
    let mut dep = existing.clone();
    let pod_spec = dep
        .spec
        .as_mut()
        .and_then(|s| s.template.spec.as_mut())
        .ok_or_else(|| AppError::BadRequest("deployment has no pod spec".to_string()))?;
    if pod_spec.containers.is_empty() {
        return Err(AppError::BadRequest("no containers to remove".to_string()));
    }
    if pod_spec.containers[0].name == container_name {
        return Err(AppError::BadRequest(
            "cannot remove primary container".to_string(),
        ));
    }
    let before = pod_spec.containers.len();
    pod_spec.containers.retain(|c| c.name != container_name);
    if pod_spec.containers.len() == before {
        return Err(AppError::NotFound(format!(
            "container '{container_name}' not found"
        )));
    }
    if let Some(annotations) = dep
        .spec
        .as_mut()
        .and_then(|s| s.template.metadata.as_mut())
        .and_then(|m| m.annotations.as_mut())
    {
        // Drop the marker the removed addon system (#171) left on older Deployments.
        annotations.remove(&format!("deckwatch.addon/{container_name}"));
    }
    let t = K8sTimer::new("deployments", "replace");
    let updated = api.replace(&name, &PostParams::default(), &dep).await;
    t.finish(updated.is_ok());
    let updated = updated?;
    let detail = deployment_detail(&updated);
    let pods = list_pods_for_deployment(&state, &ns, &updated).await?;
    let ingresses = list_ingresses_for_service(&state, &ns, &name).await?;
    Ok(Json(DeploymentDetailResponse {
        detail,
        pods,
        ingresses,
    }))
}

/// Build a k8s `Affinity` object from the request input. Returns `None` when
/// both `required` and `preferred` are empty, which clears the affinity block.
fn build_node_affinity(input: NodeAffinityInput) -> Option<Affinity> {
    let required = if input.required.is_empty() {
        None
    } else {
        Some(NodeSelector {
            node_selector_terms: input
                .required
                .into_iter()
                .map(|t| NodeSelectorTerm {
                    match_expressions: Some(
                        t.match_expressions
                            .into_iter()
                            .map(|e| NodeSelectorRequirement {
                                key: e.key,
                                operator: e.operator,
                                values: if e.values.is_empty() {
                                    None
                                } else {
                                    Some(e.values)
                                },
                            })
                            .collect(),
                    ),
                    ..Default::default()
                })
                .collect(),
        })
    };

    let preferred = if input.preferred.is_empty() {
        None
    } else {
        Some(
            input
                .preferred
                .into_iter()
                .map(|t| PreferredSchedulingTerm {
                    weight: t.weight,
                    preference: NodeSelectorTerm {
                        match_expressions: Some(
                            t.match_expressions
                                .into_iter()
                                .map(|e| NodeSelectorRequirement {
                                    key: e.key,
                                    operator: e.operator,
                                    values: if e.values.is_empty() {
                                        None
                                    } else {
                                        Some(e.values)
                                    },
                                })
                                .collect(),
                        ),
                        ..Default::default()
                    },
                })
                .collect(),
        )
    };

    if required.is_none() && preferred.is_none() {
        return None;
    }

    Some(Affinity {
        node_affinity: Some(NodeAffinity {
            required_during_scheduling_ignored_during_execution: required,
            preferred_during_scheduling_ignored_during_execution: preferred,
        }),
        ..Default::default()
    })
}

#[cfg(test)]
#[path = "deployments_tests.rs"]
mod handlers_deployments_tests;

#[cfg(test)]
#[path = "deployments_plugin_events_tests.rs"]
mod plugin_events_tests;
