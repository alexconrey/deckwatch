use std::collections::BTreeMap;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use k8s_openapi::api::core::v1::{Service, ServicePort, ServiceSpec};
use k8s_openapi::api::networking::v1::{
    HTTPIngressPath, HTTPIngressRuleValue, Ingress, IngressBackend, IngressRule,
    IngressServiceBackend, IngressSpec, IngressTLS, ServiceBackendPort,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::api::{ListParams, PostParams};
use serde::Deserialize;

use crate::audit;
use crate::error::AppError;
use crate::handlers::settings::load_settings_from_db;
use crate::kube_ext::{ingress_detail, ingress_summary, IngressDetail, IngressSummary};
use crate::metrics::K8sTimer;
use crate::state::AppState;

#[derive(serde::Serialize)]
pub struct IngressListResponse {
    pub ingresses: Vec<IngressSummary>,
}

#[derive(Deserialize)]
pub struct CreateIngressRequest {
    pub name: String,
    pub host: Option<String>,
    pub paths: Vec<IngressPathInput>,
    pub ingress_class: Option<String>,
    pub annotations: Option<BTreeMap<String, String>>,
    pub tls: Option<Vec<TlsInput>>,
    pub template: Option<String>,
}

#[derive(Deserialize)]
pub struct IngressPathInput {
    pub path: String,
    pub path_type: Option<String>,
    pub service_name: String,
    pub service_port: i32,
}

#[derive(Deserialize)]
pub struct TlsInput {
    pub hosts: Vec<String>,
    pub secret_name: Option<String>,
}

pub async fn list(
    State(state): State<AppState>,
    Path(ns): Path<String>,
) -> Result<Json<IngressListResponse>, AppError> {
    let api = state.ingresses_api(&ns)?;
    let t = K8sTimer::new("ingresses", "list");
    let ingresses = api.list(&ListParams::default()).await;
    t.finish(ingresses.is_ok());
    let ingresses = ingresses?;
    Ok(Json(IngressListResponse {
        ingresses: ingresses.iter().map(ingress_summary).collect(),
    }))
}

pub async fn get(
    State(state): State<AppState>,
    Path((ns, name)): Path<(String, String)>,
) -> Result<Json<IngressDetail>, AppError> {
    let api = state.ingresses_api(&ns)?;
    let t = K8sTimer::new("ingresses", "get");
    let ing = api.get(&name).await;
    t.finish(ing.is_ok());
    let ing = ing?;
    Ok(Json(ingress_detail(&ing)))
}

pub async fn create(
    State(state): State<AppState>,
    Path(ns): Path<String>,
    Json(req): Json<CreateIngressRequest>,
) -> Result<(StatusCode, Json<IngressDetail>), AppError> {
    let ingress = new_ingress(&state, &ns, &req).await?;
    let created = create_ingress(&state, &ns, &req, &ingress).await?;
    Ok((StatusCode::CREATED, Json(created)))
}

/// The Ingress [`create`] writes for `req` in `ns`: its rules over the named
/// ingress template, or the default one. Nothing is written.
///
/// The MCP tools check it against the workload policy before
/// [`create_ingress`] writes it; the REST API doesn't.
pub(crate) async fn new_ingress(
    state: &AppState,
    ns: &str,
    req: &CreateIngressRequest,
) -> Result<Ingress, AppError> {
    if req.name.is_empty() {
        return Err(AppError::BadRequest("name is required".to_string()));
    }
    if req.paths.is_empty() {
        return Err(AppError::BadRequest(
            "at least one path is required".to_string(),
        ));
    }

    let settings = load_settings_from_db(state).await;
    let resolved_template = if let Some(ref tpl_name) = req.template {
        settings
            .ingress_templates
            .iter()
            .find(|t| t.name == *tpl_name)
    } else {
        settings.ingress_templates.iter().find(|t| t.is_default)
    };

    let effective_class = req
        .ingress_class
        .clone()
        .or_else(|| resolved_template.and_then(|t| t.ingress_class.clone()));

    let effective_annotations = {
        let mut merged = resolved_template
            .map(|t| t.annotations.clone())
            .unwrap_or_default();
        if let Some(ref req_annots) = req.annotations {
            merged.extend(req_annots.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        if merged.is_empty() {
            None
        } else {
            Some(merged)
        }
    };

    let mut labels = BTreeMap::new();
    labels.insert(
        "app.kubernetes.io/managed-by".to_string(),
        "deckwatch".to_string(),
    );

    let http_paths: Vec<HTTPIngressPath> = req
        .paths
        .iter()
        .map(|p| HTTPIngressPath {
            path: Some(p.path.clone()),
            path_type: p.path_type.clone().unwrap_or_else(|| "Prefix".to_string()),
            backend: IngressBackend {
                service: Some(IngressServiceBackend {
                    name: p.service_name.clone(),
                    port: Some(ServiceBackendPort {
                        number: Some(p.service_port),
                        ..Default::default()
                    }),
                }),
                ..Default::default()
            },
        })
        .collect();

    let rules = vec![IngressRule {
        host: req.host.clone(),
        http: Some(HTTPIngressRuleValue { paths: http_paths }),
    }];

    let tls = tls_from(req.tls.as_deref());

    Ok(Ingress {
        metadata: ObjectMeta {
            name: Some(req.name.clone()),
            namespace: Some(ns.to_string()),
            labels: Some(labels),
            annotations: effective_annotations,
            ..Default::default()
        },
        spec: Some(IngressSpec {
            ingress_class_name: effective_class,
            rules: Some(rules),
            tls,
            ..Default::default()
        }),
        ..Default::default()
    })
}

/// Create `ingress`, built from `req` by [`new_ingress`]: the Services its
/// paths name first, where missing.
pub(crate) async fn create_ingress(
    state: &AppState,
    ns: &str,
    req: &CreateIngressRequest,
    ingress: &Ingress,
) -> Result<IngressDetail, AppError> {
    let svc_api = state.services_api(ns)?;
    for p in &req.paths {
        ensure_service(&svc_api, &p.service_name, p.service_port).await?;
    }

    let api = state.ingresses_api(ns)?;
    let t = K8sTimer::new("ingresses", "create");
    let created = api.create(&PostParams::default(), ingress).await;
    t.finish(created.is_ok());
    let created = created?;

    let host_desc = req.host.as_deref().unwrap_or("(no host)");
    if let Err(e) = audit::log_action(
        &state.db,
        "create",
        "ingress",
        &req.name,
        ns,
        &format!("created ingress for host {host_desc}"),
        "",
    )
    .await
    {
        tracing::warn!(error = %e, "failed to write audit log");
    }

    Ok(ingress_detail(&created))
}

/// `TlsInput`s as the Ingress's `spec.tls`.
fn tls_from(tls: Option<&[TlsInput]>) -> Option<Vec<IngressTLS>> {
    tls.map(|tls_list| {
        tls_list
            .iter()
            .map(|t| IngressTLS {
                hosts: Some(t.hosts.clone()),
                secret_name: t.secret_name.clone(),
            })
            .collect()
    })
}

pub async fn update(
    State(state): State<AppState>,
    Path((ns, name)): Path<(String, String)>,
    Json(req): Json<CreateIngressRequest>,
) -> Result<Json<IngressDetail>, AppError> {
    let ingress = updated_ingress(&state, &ns, &name, &req).await?;
    let updated = replace_ingress(&state, &ns, &name, &req, &ingress).await?;
    Ok(Json(updated))
}

/// The Ingress [`update`] writes: Ingress `name` in `ns` as it is now, with
/// `req`'s rules, TLS, class and annotations in place of its own. Only reads.
///
/// The MCP tools check it against the workload policy before
/// [`replace_ingress`] writes it; the REST API doesn't.
pub(crate) async fn updated_ingress(
    state: &AppState,
    ns: &str,
    name: &str,
    req: &CreateIngressRequest,
) -> Result<Ingress, AppError> {
    let api = state.ingresses_api(ns)?;
    let t = K8sTimer::new("ingresses", "get");
    let existing = api.get(name).await;
    t.finish(existing.is_ok());
    let mut ing = existing?;

    let http_paths: Vec<HTTPIngressPath> = req
        .paths
        .iter()
        .map(|p| HTTPIngressPath {
            path: Some(p.path.clone()),
            path_type: p.path_type.clone().unwrap_or_else(|| "Prefix".to_string()),
            backend: IngressBackend {
                service: Some(IngressServiceBackend {
                    name: p.service_name.clone(),
                    port: Some(ServiceBackendPort {
                        number: Some(p.service_port),
                        ..Default::default()
                    }),
                }),
                ..Default::default()
            },
        })
        .collect();

    let rules = vec![IngressRule {
        host: req.host.clone(),
        http: Some(HTTPIngressRuleValue { paths: http_paths }),
    }];

    let tls = tls_from(req.tls.as_deref());

    if let Some(spec) = ing.spec.as_mut() {
        spec.ingress_class_name = req.ingress_class.clone();
        spec.rules = Some(rules);
        spec.tls = tls;
    }

    ing.metadata.annotations = req.annotations.clone();
    Ok(ing)
}

/// Replace Ingress `name` with `ingress`, built from `req` by
/// [`updated_ingress`] (so the write fails if the Ingress changed since): the
/// Services its paths name first, where missing.
pub(crate) async fn replace_ingress(
    state: &AppState,
    ns: &str,
    name: &str,
    req: &CreateIngressRequest,
    ingress: &Ingress,
) -> Result<IngressDetail, AppError> {
    let svc_api = state.services_api(ns)?;
    for p in &req.paths {
        ensure_service(&svc_api, &p.service_name, p.service_port).await?;
    }

    let api = state.ingresses_api(ns)?;
    let t = K8sTimer::new("ingresses", "replace");
    let updated = api.replace(name, &PostParams::default(), ingress).await;
    t.finish(updated.is_ok());
    let updated = updated?;

    if let Err(e) = audit::log_action(
        &state.db,
        "update",
        "ingress",
        name,
        ns,
        "updated ingress",
        "",
    )
    .await
    {
        tracing::warn!(error = %e, "failed to write audit log");
    }

    Ok(ingress_detail(&updated))
}

pub async fn delete(
    State(state): State<AppState>,
    Path((ns, name)): Path<(String, String)>,
) -> Result<StatusCode, AppError> {
    let api = state.ingresses_api(&ns)?;
    let t = K8sTimer::new("ingresses", "delete");
    let res = api.delete(&name, &Default::default()).await;
    t.finish(res.is_ok());
    res?;

    if let Err(e) = audit::log_action(
        &state.db,
        "delete",
        "ingress",
        &name,
        &ns,
        "deleted ingress",
        "",
    )
    .await
    {
        tracing::warn!(error = %e, "failed to write audit log");
    }

    Ok(StatusCode::NO_CONTENT)
}

async fn ensure_service(
    svc_api: &kube::Api<Service>,
    name: &str,
    port: i32,
) -> Result<(), AppError> {
    let t = K8sTimer::new("services", "get");
    let get_res = svc_api.get(name).await;
    // A 404 here is expected — treat as ok=true so we don't inflate error counts
    // for the common "create if missing" path.
    let is_notfound = matches!(&get_res, Err(kube::Error::Api(e)) if e.code == 404);
    t.finish(get_res.is_ok() || is_notfound);
    match get_res {
        Ok(_) => return Ok(()),
        Err(kube::Error::Api(e)) if e.code == 404 => {}
        Err(e) => return Err(e.into()),
    }

    let mut labels = BTreeMap::new();
    labels.insert("app".to_string(), name.to_string());
    labels.insert(
        "app.kubernetes.io/managed-by".to_string(),
        "deckwatch".to_string(),
    );

    let mut selector = BTreeMap::new();
    selector.insert("app".to_string(), name.to_string());

    let svc = Service {
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            labels: Some(labels),
            ..Default::default()
        },
        spec: Some(ServiceSpec {
            selector: Some(selector),
            ports: Some(vec![ServicePort {
                port,
                target_port: Some(IntOrString::Int(port)),
                protocol: Some("TCP".to_string()),
                ..Default::default()
            }]),
            type_: Some("ClusterIP".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };

    let t = K8sTimer::new("services", "create");
    let res = svc_api.create(&PostParams::default(), &svc).await;
    t.finish(res.is_ok());
    res?;
    Ok(())
}

#[cfg(test)]
#[path = "ingresses_tests.rs"]
mod tests;
