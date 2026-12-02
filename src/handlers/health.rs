use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use serde_json::{json, Value};

use crate::state::AppState;

/// Liveness: the HTTP server answers, and the GitOps watcher has made
/// progress recently. The watcher runs on its own task, so without the
/// heartbeat check a wedged watcher left a pod that looked healthy (#445).
/// Before the watcher's first beat (startup) it doesn't count.
pub async fn healthz() -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default();
    healthz_for(crate::watcher::heartbeat().check(now))
}

fn healthz_for(
    watcher: crate::watcher::WatcherHealth,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    match watcher {
        crate::watcher::WatcherHealth::Stale {
            age_secs,
            limit_secs,
        } => {
            tracing::error!(
                last_tick_age_secs = age_secs,
                limit_secs,
                "GitOps watcher has made no progress; failing the liveness check"
            );
            Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "status": "error",
                    "message": format!(
                        "GitOps watcher has made no progress for {age_secs}s (limit {limit_secs}s)"
                    ),
                })),
            ))
        }
        _ => Ok(Json(json!({ "status": "ok" }))),
    }
}

pub async fn features(State(state): State<AppState>) -> Json<Value> {
    let settings = crate::handlers::settings::load_settings_from_db(&state).await;
    Json(json!({
        "prometheus": settings.prometheus_enabled,
        "registry": state.registry_enabled,
    }))
}

pub async fn readyz(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    match state.kube_client.apiserver_version().await {
        Ok(_) => Ok(Json(json!({ "status": "ok" }))),
        Err(e) => Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "error",
                "message": format!("Cannot reach Kubernetes API: {e}")
            })),
        )),
    }
}

#[cfg(test)]
#[path = "health_tests.rs"]
mod tests;
