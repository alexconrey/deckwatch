use std::collections::BTreeMap;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use k8s_openapi::api::apps::v1::{Deployment, DeploymentSpec};
use k8s_openapi::api::core::v1::{
    Container, ContainerPort, EnvVar, HTTPGetAction, PodSpec, PodTemplateSpec, Probe,
    ResourceRequirements,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::api::{ListParams, Patch, PatchParams, PostParams};
use sea_orm::ActiveValue::Set;
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter};
use serde::{Deserialize, Serialize};

use crate::entities::application_plugins;
use crate::entities::applications;
use crate::error::AppError;
use crate::kube_ext::{
    compute_application_health, cronjob_summary, deployment_summary, ApplicationDetail,
    ApplicationGitConfig, ApplicationSummary, CronJobSummary, DeploymentSummary,
};
use crate::metrics::K8sTimer;
use crate::plugin_events::PluginEventReport;
use crate::state::AppState;
use crate::watcher::ann;

const APP_LABEL: &str = "deckwatch.io/application";
const MANAGED_BY_LABEL: &str = "app.kubernetes.io/managed-by";
const MANAGED_BY: &str = "deckwatch";

/// Sentinel image used when we seed a Deployment for a GitOps-backed app
/// before the first kaniko build has completed. It intentionally does not
/// exist in any registry: the resulting ImagePullBackOff is the signal to
/// the operator that a build is still pending. Once `watcher::monitor_builds`
/// promotes a successful build, the image is patched to the real
/// `<oci-repo>:<sha>` tag.
pub const GITOPS_PLACEHOLDER_IMAGE: &str = "deckwatch-placeholder:awaiting-build";

fn member_selector(app_name: &str) -> String {
    format!("{APP_LABEL}={app_name}")
}

fn now_utc() -> sea_orm::prelude::DateTimeUtc {
    use std::time::SystemTime;
    let d = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("system clock before UNIX epoch");
    sea_orm::prelude::DateTimeUtc::from_timestamp(d.as_secs() as i64, d.subsec_nanos())
        .expect("timestamp out of range")
}

// ============================================================
// Requests / responses
// ============================================================

#[derive(Serialize)]
pub struct ApplicationListResponse {
    pub applications: Vec<ApplicationSummary>,
}

/// Response of application create: the application, plus what the plugins
/// that ran on its starter Deployment reported (warnings included, even on
/// success).
#[derive(Serialize, Debug)]
pub struct ApplicationCreateResponse {
    #[serde(flatten)]
    pub application: ApplicationDetail,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub plugin_events: Vec<PluginEventReport>,
}

#[derive(Deserialize)]
pub struct ApplicationRequest {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub git: Option<ApplicationGitConfig>,
    #[serde(default)]
    pub create_deployment: Option<bool>,
    #[serde(default)]
    pub template_id: Option<String>,
}

#[derive(Deserialize)]
pub struct ApplicationUpdateRequest {
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_field")]
    pub git: Option<Option<ApplicationGitConfig>>,
}

fn deserialize_optional_field<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<T>::deserialize(deserializer)?))
}

#[derive(Deserialize)]
pub struct AddMemberRequest {
    pub kind: String,
    pub resource_name: String,
}

#[derive(Deserialize)]
pub struct DeleteQuery {
    #[serde(default)]
    pub cascade: Option<bool>,
}

// ============================================================
// Handlers
// ============================================================

pub async fn list(
    State(state): State<AppState>,
    Path(ns): Path<String>,
) -> Result<Json<ApplicationListResponse>, AppError> {
    let rows = applications::Entity::find()
        .filter(applications::Column::Namespace.eq(&ns))
        .all(&state.db)
        .await
        .map_err(|e| AppError::BadRequest(format!("database error: {e}")))?;

    let dep_api = state.deployments_api(&ns)?;
    let cj_api = state.cronjobs_api(&ns)?;

    // Fetch deployments and cronjobs for all applications concurrently instead
    // of making 2 sequential K8s API calls per application row (N+1 pattern).
    let k8s_results = futures::future::join_all(rows.iter().map(|row| {
        let dep_api = dep_api.clone();
        let cj_api = cj_api.clone();
        let sel = member_selector(&row.name);
        async move {
            let member_lp = ListParams::default().labels(&sel);
            let t_dep = K8sTimer::new("deployments", "list");
            let t_cj = K8sTimer::new("cronjobs", "list");
            let (deps_res, cjs_res) =
                futures::future::join(dep_api.list(&member_lp), cj_api.list(&member_lp)).await;
            t_dep.finish(deps_res.is_ok());
            t_cj.finish(cjs_res.is_ok());
            (deps_res, cjs_res)
        }
    }))
    .await;

    let mut applications = Vec::with_capacity(rows.len());
    for (row, (deps_res, cjs_res)) in rows.iter().zip(k8s_results) {
        let deps = deps_res?;
        let cjs = cjs_res?;

        let dep_summaries: Vec<DeploymentSummary> = deps.iter().map(deployment_summary).collect();
        let git_config: Option<ApplicationGitConfig> = row
            .git_config
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok());
        let gitops_enabled = git_config.is_some()
            || deps.iter().any(|d| {
                d.metadata
                    .annotations
                    .as_ref()
                    .and_then(|a| a.get(&ann("git-enabled")))
                    .map(|v| v == "true")
                    .unwrap_or(false)
            });
        let health = compute_application_health(&dep_summaries);

        applications.push(ApplicationSummary {
            name: row.name.clone(),
            namespace: ns.clone(),
            description: row.description.clone(),
            created_at: Some(row.created_at.to_string()),
            deployment_count: deps.items.len(),
            cronjob_count: cjs.items.len(),
            health,
            gitops_enabled,
        });
    }

    Ok(Json(ApplicationListResponse { applications }))
}

pub async fn get(
    State(state): State<AppState>,
    Path((ns, name)): Path<(String, String)>,
) -> Result<Json<ApplicationDetail>, AppError> {
    let app_id = format!("{ns}/{name}");
    let row = applications::Entity::find_by_id(&app_id)
        .one(&state.db)
        .await
        .map_err(|e| AppError::BadRequest(format!("database error: {e}")))?
        .ok_or_else(|| AppError::NotFound(format!("application '{name}' not found")))?;

    let dep_api = state.deployments_api(&ns)?;
    let cj_api = state.cronjobs_api(&ns)?;
    let lp = ListParams::default().labels(&member_selector(&name));
    let t = K8sTimer::new("deployments", "list");
    let deps = dep_api.list(&lp).await;
    t.finish(deps.is_ok());
    let deps = deps?;
    let t = K8sTimer::new("cronjobs", "list");
    let cjs = cj_api.list(&lp).await;
    t.finish(cjs.is_ok());
    let cjs = cjs?;

    let deployments: Vec<DeploymentSummary> = deps.iter().map(deployment_summary).collect();
    let cronjobs: Vec<CronJobSummary> = cjs.iter().map(cronjob_summary).collect();
    let health = compute_application_health(&deployments);

    let git: Option<ApplicationGitConfig> = row
        .git_config
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok());

    // Load plugin associations for this application.
    let plugin_rows = application_plugins::Entity::find()
        .filter(application_plugins::Column::ApplicationId.eq(&app_id))
        .all(&state.db)
        .await
        .unwrap_or_default();
    let plugins: Vec<String> = plugin_rows.into_iter().map(|r| r.plugin_name).collect();

    Ok(Json(ApplicationDetail {
        name: row.name,
        namespace: ns,
        description: row.description,
        created_at: Some(row.created_at.to_string()),
        updated_at: Some(row.updated_at.to_string()),
        git,
        deployments,
        cronjobs,
        health,
        plugins,
    }))
}

pub async fn create(
    State(state): State<AppState>,
    Path(ns): Path<String>,
    Json(req): Json<ApplicationRequest>,
) -> Result<(StatusCode, Json<ApplicationCreateResponse>), AppError> {
    if req.name.is_empty() {
        return Err(AppError::BadRequest("name is required".to_string()));
    }
    if !req
        .name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        || req.name.len() > 53
    {
        return Err(AppError::BadRequest(
            "name must be lowercase alphanumeric or '-', <= 53 chars".to_string(),
        ));
    }

    let app_id = format!("{ns}/{}", req.name);
    let existing = applications::Entity::find_by_id(&app_id)
        .one(&state.db)
        .await
        .map_err(|e| AppError::BadRequest(format!("database error: {e}")))?;
    if existing.is_some() {
        return Err(AppError::BadRequest(format!(
            "application '{}' already exists",
            req.name
        )));
    }

    let now = now_utc();
    let git_config_json = req
        .git
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| AppError::BadRequest(format!("failed to serialize git config: {e}")))?;

    let model = applications::ActiveModel {
        id: Set(app_id),
        name: Set(req.name.clone()),
        namespace: Set(ns.clone()),
        description: Set(req.description.clone().unwrap_or_default()),
        team: Set(String::new()),
        deployment_name: Set(Some(req.name.clone())),
        git_config: Set(git_config_json),
        observability: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
    };
    applications::Entity::insert(model)
        .exec(&state.db)
        .await
        .map_err(|e| AppError::BadRequest(format!("database error: {e}")))?;

    let should_seed = req.create_deployment.unwrap_or(false) || req.git.is_some();
    let mut plugin_events = Vec::new();
    if should_seed {
        let template_id = req.template_id.as_deref().unwrap_or("web-app");
        match create_seed_deployment(&state, &ns, &req.name, template_id, req.git.as_ref()).await {
            Ok(events) => plugin_events = events,
            Err(e) => {
                let _ = applications::Entity::delete_by_id(format!("{ns}/{}", req.name))
                    .exec(&state.db)
                    .await;
                return Err(e);
            }
        }
    }

    let Json(application) = get(State(state), Path((ns, req.name))).await?;
    Ok((
        StatusCode::CREATED,
        Json(ApplicationCreateResponse {
            application,
            plugin_events,
        }),
    ))
}

pub async fn update(
    State(state): State<AppState>,
    Path((ns, name)): Path<(String, String)>,
    Json(req): Json<ApplicationUpdateRequest>,
) -> Result<Json<ApplicationDetail>, AppError> {
    let app_id = format!("{ns}/{name}");
    let existing = applications::Entity::find_by_id(&app_id)
        .one(&state.db)
        .await
        .map_err(|e| AppError::BadRequest(format!("database error: {e}")))?
        .ok_or_else(|| AppError::NotFound(format!("application '{name}' not found")))?;

    let mut active: applications::ActiveModel = existing.into();

    if let Some(desc) = req.description {
        active.description = Set(desc);
    }
    if let Some(git) = req.git {
        let git_json = git
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| AppError::BadRequest(format!("failed to serialize git config: {e}")))?;
        active.git_config = Set(git_json);
    }
    active.updated_at = Set(now_utc());

    active
        .update(&state.db)
        .await
        .map_err(|e| AppError::BadRequest(format!("database error: {e}")))?;

    get(State(state), Path((ns, name))).await
}

pub async fn delete(
    State(state): State<AppState>,
    Path((ns, name)): Path<(String, String)>,
    Query(query): Query<DeleteQuery>,
) -> Result<StatusCode, AppError> {
    let dep_api = state.deployments_api(&ns)?;
    let cj_api = state.cronjobs_api(&ns)?;
    let selector = member_selector(&name);
    let lp = ListParams::default().labels(&selector);

    let cascade = query.cascade.unwrap_or(false);
    if cascade {
        let t = K8sTimer::new("deployments", "list");
        let dep_list = dep_api.list(&lp).await;
        t.finish(dep_list.is_ok());
        for dep in dep_list?.iter() {
            if let Some(dn) = dep.metadata.name.as_deref() {
                let t = K8sTimer::new("deployments", "delete");
                let res = dep_api.delete(dn, &Default::default()).await;
                t.finish(res.is_ok());
            }
        }
        let t = K8sTimer::new("cronjobs", "list");
        let cj_list = cj_api.list(&lp).await;
        t.finish(cj_list.is_ok());
        for cj in cj_list?.iter() {
            if let Some(cn) = cj.metadata.name.as_deref() {
                let t = K8sTimer::new("cronjobs", "delete");
                let res = cj_api.delete(cn, &Default::default()).await;
                t.finish(res.is_ok());
            }
        }
    } else {
        let null_label: BTreeMap<String, Option<String>> =
            [(APP_LABEL.to_string(), None)].into_iter().collect();
        let patch = serde_json::json!({
            "metadata": { "labels": null_label }
        });
        let t = K8sTimer::new("deployments", "list");
        let dep_list = dep_api.list(&lp).await;
        t.finish(dep_list.is_ok());
        for dep in dep_list?.iter() {
            if let Some(dn) = dep.metadata.name.as_deref() {
                let t = K8sTimer::new("deployments", "patch");
                let res = dep_api
                    .patch(dn, &PatchParams::default(), &Patch::Merge(&patch))
                    .await;
                t.finish(res.is_ok());
            }
        }
        let t = K8sTimer::new("cronjobs", "list");
        let cj_list = cj_api.list(&lp).await;
        t.finish(cj_list.is_ok());
        for cj in cj_list?.iter() {
            if let Some(cn) = cj.metadata.name.as_deref() {
                let t = K8sTimer::new("cronjobs", "patch");
                let res = cj_api
                    .patch(cn, &PatchParams::default(), &Patch::Merge(&patch))
                    .await;
                t.finish(res.is_ok());
            }
        }
    }

    let app_id = format!("{ns}/{name}");
    applications::Entity::delete_by_id(&app_id)
        .exec(&state.db)
        .await
        .map_err(|e| AppError::BadRequest(format!("database error: {e}")))?;
    state.plugin_telemetry.forget_application(&app_id);

    Ok(StatusCode::NO_CONTENT)
}

pub async fn add_member(
    State(state): State<AppState>,
    Path((ns, name)): Path<(String, String)>,
    Json(req): Json<AddMemberRequest>,
) -> Result<StatusCode, AppError> {
    let app_id = format!("{ns}/{name}");
    let existing = applications::Entity::find_by_id(&app_id)
        .one(&state.db)
        .await
        .map_err(|e| AppError::BadRequest(format!("database error: {e}")))?;
    if existing.is_none() {
        return Err(AppError::NotFound(format!(
            "application '{name}' not found"
        )));
    }

    let patch = serde_json::json!({
        "metadata": { "labels": { "deckwatch.io/application": name } }
    });
    let params = PatchParams::default();

    match req.kind.as_str() {
        "Deployment" => {
            let api = state.deployments_api(&ns)?;
            let t = K8sTimer::new("deployments", "patch");
            let res = api
                .patch(&req.resource_name, &params, &Patch::Merge(&patch))
                .await;
            t.finish(res.is_ok());
            res?;
        }
        "CronJob" => {
            let api = state.cronjobs_api(&ns)?;
            let t = K8sTimer::new("cronjobs", "patch");
            let res = api
                .patch(&req.resource_name, &params, &Patch::Merge(&patch))
                .await;
            t.finish(res.is_ok());
            res?;
        }
        other => {
            return Err(AppError::BadRequest(format!(
                "unsupported member kind '{other}' (expected Deployment or CronJob)"
            )));
        }
    }

    Ok(StatusCode::NO_CONTENT)
}

pub async fn remove_member(
    State(state): State<AppState>,
    Path((ns, name, kind, resource_name)): Path<(String, String, String, String)>,
) -> Result<StatusCode, AppError> {
    let app_id = format!("{ns}/{name}");
    let existing = applications::Entity::find_by_id(&app_id)
        .one(&state.db)
        .await
        .map_err(|e| AppError::BadRequest(format!("database error: {e}")))?;
    if existing.is_none() {
        return Err(AppError::NotFound(format!(
            "application '{name}' not found"
        )));
    }

    let null_label: BTreeMap<String, Option<String>> =
        [(APP_LABEL.to_string(), None)].into_iter().collect();
    let patch = serde_json::json!({
        "metadata": { "labels": null_label }
    });
    let params = PatchParams::default();

    match kind.as_str() {
        "Deployment" => {
            let api = state.deployments_api(&ns)?;
            let t = K8sTimer::new("deployments", "patch");
            let res = api
                .patch(&resource_name, &params, &Patch::Merge(&patch))
                .await;
            t.finish(res.is_ok());
            res?;
        }
        "CronJob" => {
            let api = state.cronjobs_api(&ns)?;
            let t = K8sTimer::new("cronjobs", "patch");
            let res = api
                .patch(&resource_name, &params, &Patch::Merge(&patch))
                .await;
            t.finish(res.is_ok());
            res?;
        }
        other => {
            return Err(AppError::BadRequest(format!(
                "unsupported member kind '{other}' (expected Deployment or CronJob)"
            )));
        }
    }

    Ok(StatusCode::NO_CONTENT)
}

// ============================================================
// Seed deployment (template default: web-app)
// ============================================================

struct SeedTemplate {
    image: String,
    replicas: i32,
    port: Option<i32>,
    cpu_request: Option<String>,
    memory_request: Option<String>,
    cpu_limit: Option<String>,
    memory_limit: Option<String>,
    readiness_path: Option<String>,
    command: Option<Vec<String>>,
    args: Option<Vec<String>>,
}

fn seed_template(id: &str) -> SeedTemplate {
    match id {
        "worker" => SeedTemplate {
            image: "".to_string(),
            replicas: 1,
            port: None,
            cpu_request: Some("200m".to_string()),
            memory_request: Some("256Mi".to_string()),
            cpu_limit: Some("1".to_string()),
            memory_limit: Some("512Mi".to_string()),
            readiness_path: None,
            command: None,
            args: None,
        },
        "cron-job" => SeedTemplate {
            image: "alpine:3".to_string(),
            replicas: 0,
            port: None,
            cpu_request: Some("100m".to_string()),
            memory_request: Some("128Mi".to_string()),
            cpu_limit: Some("500m".to_string()),
            memory_limit: Some("256Mi".to_string()),
            readiness_path: None,
            command: Some(vec!["/bin/sh".to_string(), "-c".to_string()]),
            args: Some(vec![
                "echo 'replace me with your cron command' && sleep 5".to_string()
            ]),
        },
        "static-site" => SeedTemplate {
            image: "nginx:1.27-alpine".to_string(),
            replicas: 1,
            port: Some(80),
            cpu_request: Some("50m".to_string()),
            memory_request: Some("64Mi".to_string()),
            cpu_limit: Some("200m".to_string()),
            memory_limit: Some("128Mi".to_string()),
            readiness_path: Some("/".to_string()),
            command: None,
            args: None,
        },
        // Default: "web-app"
        _ => SeedTemplate {
            image: "nginx:1.27-alpine".to_string(),
            replicas: 1,
            port: Some(80),
            cpu_request: Some("100m".to_string()),
            memory_request: Some("128Mi".to_string()),
            cpu_limit: Some("500m".to_string()),
            memory_limit: Some("256Mi".to_string()),
            readiness_path: Some("/".to_string()),
            command: None,
            args: None,
        },
    }
}

/// Create the application's starter Deployment from a template. Plugins run
/// on it as on any Deployment create; returns what they reported.
async fn create_seed_deployment(
    state: &AppState,
    ns: &str,
    app_name: &str,
    template_id: &str,
    git: Option<&ApplicationGitConfig>,
) -> Result<Vec<PluginEventReport>, AppError> {
    let tmpl = seed_template(template_id);

    let mut labels = BTreeMap::new();
    labels.insert("app".to_string(), app_name.to_string());
    labels.insert(MANAGED_BY_LABEL.to_string(), MANAGED_BY.to_string());
    labels.insert(APP_LABEL.to_string(), app_name.to_string());

    let ports = tmpl.port.map(|p| {
        vec![ContainerPort {
            container_port: p,
            ..Default::default()
        }]
    });

    let readiness_probe = tmpl.readiness_path.as_ref().and_then(|path| {
        tmpl.port.map(|p| Probe {
            http_get: Some(HTTPGetAction {
                path: Some(path.clone()),
                port: IntOrString::Int(p),
                ..Default::default()
            }),
            initial_delay_seconds: Some(5),
            period_seconds: Some(10),
            ..Default::default()
        })
    });

    let resources = build_resources(
        tmpl.cpu_request.clone(),
        tmpl.memory_request.clone(),
        tmpl.cpu_limit.clone(),
        tmpl.memory_limit.clone(),
    );

    let image = if git.is_some() {
        GITOPS_PLACEHOLDER_IMAGE.to_string()
    } else {
        tmpl.image
    };

    let container = Container {
        name: app_name.to_string(),
        image: Some(image),
        ports,
        command: tmpl.command,
        args: tmpl.args,
        resources,
        readiness_probe,
        env: None::<Vec<EnvVar>>,
        ..Default::default()
    };

    let mut annotations: BTreeMap<String, String> = BTreeMap::new();
    if let Some(g) = git {
        annotations.insert(ann("git-enabled"), "true".to_string());
        annotations.insert(ann("git-repo"), g.repo_url.clone());
        annotations.insert(
            ann("git-branch"),
            g.branch.clone().unwrap_or_else(|| "main".to_string()),
        );
        if let Some(secret) = &g.token_secret {
            annotations.insert(ann("git-token-secret"), secret.clone());
        }
    }
    let annotations = if annotations.is_empty() {
        None
    } else {
        Some(annotations)
    };

    let mut deployment = Deployment {
        metadata: ObjectMeta {
            name: Some(app_name.to_string()),
            namespace: Some(ns.to_string()),
            labels: Some(labels.clone()),
            annotations,
            ..Default::default()
        },
        spec: Some(DeploymentSpec {
            replicas: Some(tmpl.replicas),
            selector: LabelSelector {
                match_labels: Some(BTreeMap::from([("app".to_string(), app_name.to_string())])),
                ..Default::default()
            },
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(labels),
                    ..Default::default()
                }),
                spec: Some(PodSpec {
                    containers: vec![container],
                    ..Default::default()
                }),
            },
            ..Default::default()
        }),
        ..Default::default()
    };

    let dep_api = state.deployments_api(ns)?;
    // The plugin step of a Deployment create, as for any other.
    let plugins = crate::handlers::deployments::run_plugins(
        state,
        ns,
        &mut deployment,
        crate::plugins::Trigger::DeploymentCreate,
    )
    .await;
    let plugin_events = plugins.events();
    let t = K8sTimer::new("deployments", "create");
    let res = dep_api.create(&PostParams::default(), &deployment).await;
    t.finish(res.is_ok());
    plugins.written(state, ns, &res?);
    Ok(plugin_events)
}

fn build_resources(
    cpu_req: Option<String>,
    mem_req: Option<String>,
    cpu_lim: Option<String>,
    mem_lim: Option<String>,
) -> Option<ResourceRequirements> {
    let mut requests = BTreeMap::new();
    if let Some(v) = cpu_req {
        requests.insert("cpu".to_string(), Quantity(v));
    }
    if let Some(v) = mem_req {
        requests.insert("memory".to_string(), Quantity(v));
    }
    let mut limits = BTreeMap::new();
    if let Some(v) = cpu_lim {
        limits.insert("cpu".to_string(), Quantity(v));
    }
    if let Some(v) = mem_lim {
        limits.insert("memory".to_string(), Quantity(v));
    }
    if requests.is_empty() && limits.is_empty() {
        None
    } else {
        Some(ResourceRequirements {
            requests: if requests.is_empty() {
                None
            } else {
                Some(requests)
            },
            limits: if limits.is_empty() {
                None
            } else {
                Some(limits)
            },
            ..Default::default()
        })
    }
}

// ============================================================
// Application plugin association handlers
// ============================================================

/// Summary of an application<->plugin association.
#[derive(Serialize)]
pub struct ApplicationPluginEntry {
    pub plugin_name: String,
    pub created_at: String,
    /// Whether the plugin is currently loaded (vs configured but fetch failed).
    pub is_loaded: bool,
}

/// POST /api/namespaces/{ns}/applications/{name}/plugins/{plugin}
///
/// Associate a plugin with an application. Idempotent — inserting a duplicate
/// association is silently ignored via the unique index.
pub async fn add_plugin(
    State(state): State<AppState>,
    Path((ns, name, plugin_name)): Path<(String, String, String)>,
) -> Result<StatusCode, AppError> {
    let app_id = format!("{ns}/{name}");

    // Verify application exists.
    let _app = applications::Entity::find_by_id(&app_id)
        .one(&state.db)
        .await
        .map_err(|e| AppError::BadRequest(format!("database error: {e}")))?
        .ok_or_else(|| AppError::NotFound(format!("application '{name}' not found")))?;

    // Verify plugin is loaded using case-insensitive name match (Bug 2).
    // Capture the canonical name so we store it consistently.
    let canonical_name = {
        let plugins = state.plugins.read().await;
        plugins
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(&plugin_name))
            .map(|p| p.name.clone())
            .ok_or_else(|| {
                AppError::NotFound(format!(
                    "plugin '{plugin_name}' not loaded — check Settings > Plugins"
                ))
            })?
    };

    // Bug 1: idempotency — check for an existing association before inserting.
    // Use a case-insensitive comparison in the DB query (Bug 2).
    use sea_orm::sea_query::{Expr, Func};
    let existing = application_plugins::Entity::find()
        .filter(application_plugins::Column::ApplicationId.eq(&app_id))
        .filter(
            Expr::expr(Func::lower(Expr::col(
                application_plugins::Column::PluginName,
            )))
            .eq(canonical_name.to_lowercase()),
        )
        .one(&state.db)
        .await
        .map_err(|e| AppError::BadRequest(format!("database error: {e}")))?;

    if existing.is_some() {
        // Already associated — honour the idempotency contract and return success.
        return Ok(StatusCode::OK);
    }

    let model = application_plugins::ActiveModel {
        id: Set(uuid::Uuid::new_v4().to_string()),
        application_id: Set(app_id.clone()),
        plugin_name: Set(canonical_name.clone()),
        created_at: Set(now_utc()),
    };

    application_plugins::Entity::insert(model)
        .exec(&state.db)
        .await
        .map_err(|e| AppError::BadRequest(format!("database error: {e}")))?;

    crate::audit::log_action(
        &state.db,
        "create",
        "application-plugin",
        &canonical_name,
        &ns,
        &format!("associated plugin '{canonical_name}' with application '{name}'"),
        "",
    )
    .await
    .ok();

    Ok(StatusCode::NO_CONTENT)
}

/// DELETE /api/namespaces/{ns}/applications/{name}/plugins/{plugin}
///
/// Remove a plugin association from an application.
pub async fn remove_plugin(
    State(state): State<AppState>,
    Path((ns, name, plugin_name)): Path<(String, String, String)>,
) -> Result<StatusCode, AppError> {
    let app_id = format!("{ns}/{name}");

    // Bug 2: use case-insensitive comparison so that "AWS" and "aws" resolve to
    // the same stored row regardless of how the name was originally cased.
    use sea_orm::sea_query::{Expr, Func};
    let deleted = application_plugins::Entity::delete_many()
        .filter(application_plugins::Column::ApplicationId.eq(&app_id))
        .filter(
            Expr::expr(Func::lower(Expr::col(
                application_plugins::Column::PluginName,
            )))
            .eq(plugin_name.to_lowercase()),
        )
        .exec(&state.db)
        .await
        .map_err(|e| AppError::BadRequest(format!("database error: {e}")))?;

    if deleted.rows_affected == 0 {
        return Err(AppError::NotFound(format!(
            "plugin '{plugin_name}' not associated with application '{name}'"
        )));
    }

    crate::audit::log_action(
        &state.db,
        "delete",
        "application-plugin",
        &plugin_name,
        &ns,
        &format!("removed plugin '{plugin_name}' from application '{name}'"),
        "",
    )
    .await
    .ok();

    Ok(StatusCode::NO_CONTENT)
}

/// GET /api/namespaces/{ns}/applications/{name}/plugins
///
/// List all plugins associated with an application.
pub async fn list_plugins_for_app(
    State(state): State<AppState>,
    Path((ns, name)): Path<(String, String)>,
) -> Result<Json<Vec<ApplicationPluginEntry>>, AppError> {
    let app_id = format!("{ns}/{name}");

    let rows = application_plugins::Entity::find()
        .filter(application_plugins::Column::ApplicationId.eq(&app_id))
        .all(&state.db)
        .await
        .map_err(|e| AppError::BadRequest(format!("database error: {e}")))?;

    let loaded = state.plugins.read().await;
    let entries: Vec<ApplicationPluginEntry> = rows
        .iter()
        .map(|r| {
            let is_loaded = loaded.iter().any(|p| p.name == r.plugin_name);
            ApplicationPluginEntry {
                plugin_name: r.plugin_name.clone(),
                created_at: r.created_at.to_string(),
                is_loaded,
            }
        })
        .collect();

    Ok(Json(entries))
}

#[cfg(test)]
#[path = "applications_tests.rs"]
mod handlers_applications_tests;
