#![allow(dead_code, unused_imports)]
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::time::Instant;

use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::batch::v1::{CronJob, Job, JobSpec};
use k8s_openapi::api::core::v1::{
    Container, EnvVar, NodeAffinity, NodeSelector, NodeSelectorRequirement, NodeSelectorTerm,
    PodSpec, PodTemplateSpec, Secret,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::api::{ListParams, LogParams, Patch, PatchParams, PostParams};
use kube::{Api, ResourceExt};

use sea_orm::entity::prelude::*;
use sea_orm::ActiveModelTrait;
use sea_orm::ActiveValue::Set;

use crate::entities::application_plugin_resources;
use crate::entities::builds;
use crate::entities::gitops_configs;
use crate::kube_ext::deployment_phase;
use crate::metrics;
use crate::outbound::github::GitHubToken;
use crate::outbound::{
    CredentialSource, EndpointBinding, EndpointId, EndpointPolicy, EndpointSettings,
};
use crate::plugins::{SidecarSpec, VolumeMountSpec, VolumeSpec};
use crate::state::AppState;

/// Return the current UTC time as a `DateTimeUtc` without requiring a direct
/// `chrono` dependency.
fn now_utc() -> DateTimeUtc {
    use std::time::SystemTime;
    let d = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("system clock before UNIX epoch");
    DateTimeUtc::from_timestamp(d.as_secs() as i64, d.subsec_nanos())
        .expect("timestamp out of range")
}

const ANN_PREFIX: &str = "deckwatch.io";

pub fn ann(key: &str) -> String {
    format!("{ANN_PREFIX}/{key}")
}

pub fn get_ann<'a>(dep: &'a Deployment, key: &str) -> Option<&'a str> {
    dep.metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(&ann(key)))
        .map(|s| s.as_str())
}

/// OCI destination for the built image. Reads the new `oci-repository`
/// annotation, falling back to the legacy `ecr-repository` for deployments
/// configured before the OCI-generic switch.
pub fn get_oci_repository(dep: &Deployment) -> Option<&str> {
    get_ann(dep, "oci-repository").or_else(|| get_ann(dep, "ecr-repository"))
}

/// Time limits on the watcher's stages. One task runs every stage in turn,
/// so a stage that never finishes (a request with no answer, a plugin that
/// hangs) would otherwise stop all GitOps polling, build monitoring and
/// reconciliation for good (#445). The limits are well above what a healthy
/// stage takes: they exist to end a wedged stage, not to hurry a slow one.
/// A stage that hits its limit is logged and skipped for this cycle; the next
/// stage and the next cycle run as usual.
pub(crate) mod stage_limits {
    use std::time::Duration;

    /// One gitops config's check (git HEAD, changed files, build kickoff)
    /// inside `poll_cycle`. Each git request already has its own timeouts
    /// (`outbound::Purpose::Git`); this bounds the check as a whole.
    pub const GIT_CHECK: Duration = Duration::from_secs(120);
    /// All of `poll_cycle`. Each config is bounded by [`GIT_CHECK`].
    pub const POLL_CYCLE: Duration = Duration::from_secs(600);
    pub const MONITOR_BUILDS: Duration = Duration::from_secs(180);
    pub const OTEL_INJECTION: Duration = Duration::from_secs(180);
    pub const RESOURCE_GAUGES: Duration = Duration::from_secs(120);
    /// The least time the plugin reconcilers get; see [`plugin_stage`].
    pub const PLUGIN_STAGE_MIN: Duration = Duration::from_secs(300);

    /// The limit on a stage that calls plugins (`reconcile_application_plugins`,
    /// `reconcile_pending_resources`): at least [`PLUGIN_STAGE_MIN`], and
    /// room for several calls that each run up to the plugin call time limit
    /// (`DECKWATCH_PLUGIN_CALL_TIMEOUT`), so raising that limit doesn't get
    /// the stage cut short.
    pub fn plugin_stage(call_timeout: Option<Duration>) -> Duration {
        call_timeout
            .map(|t| t.saturating_mul(5))
            .unwrap_or_default()
            .max(PLUGIN_STAGE_MIN)
    }

    /// The longest the watcher can go between two heartbeats while it is
    /// working normally: the longest single stage, since it beats after each
    /// stage and after each config's git check. (`POLL_CYCLE` isn't counted:
    /// `poll_cycle` beats after every config.)
    pub fn longest_between_beats(call_timeout: Option<Duration>) -> Duration {
        [
            GIT_CHECK,
            MONITOR_BUILDS,
            OTEL_INJECTION,
            RESOURCE_GAUGES,
            plugin_stage(call_timeout),
        ]
        .into_iter()
        .max()
        .unwrap_or_default()
    }
}

/// When the watcher last made progress, for `/api/healthz` (the liveness
/// probe) and the `deckwatch_watcher_last_tick_timestamp_seconds` gauge.
///
/// The watcher beats when it starts and after every stage and every gitops
/// config it checks. Stage time limits ([`stage_limits`]) end any stage that
/// waits too long, so the heartbeat only goes stale if the watcher is stuck
/// somewhere a time limit can't reach (blocking code, a dead task). Then
/// `/api/healthz` fails and Kubernetes restarts the container.
pub struct Heartbeat {
    /// Unix seconds of the last beat; 0 until the watcher starts.
    last: std::sync::atomic::AtomicI64,
    /// Seconds without a beat after which the watcher counts as stuck; 0
    /// turns the check off.
    stale_after: std::sync::atomic::AtomicU64,
}

/// What [`Heartbeat::check`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatcherHealth {
    /// The watcher hasn't started yet (deckwatch is still starting up).
    NotStarted,
    /// The staleness check is off (`DECKWATCH_WATCHER_STALE_AFTER=0`).
    Unchecked,
    /// The watcher beat `age_secs` ago, within the limit.
    Healthy { age_secs: i64 },
    /// The watcher hasn't beaten for `age_secs`, more than `limit_secs`.
    Stale { age_secs: i64, limit_secs: u64 },
}

impl WatcherHealth {
    pub fn is_stale(self) -> bool {
        matches!(self, WatcherHealth::Stale { .. })
    }
}

/// The default for `DECKWATCH_WATCHER_STALE_AFTER`, in seconds.
pub const DEFAULT_WATCHER_STALE_AFTER_SECS: u64 = 600;

impl Heartbeat {
    pub const fn new(stale_after_secs: u64) -> Self {
        Self {
            last: std::sync::atomic::AtomicI64::new(0),
            stale_after: std::sync::atomic::AtomicU64::new(stale_after_secs),
        }
    }

    /// Record progress now.
    pub fn beat(&self) {
        self.beat_at(now_utc().timestamp());
    }

    pub fn beat_at(&self, unix_secs: i64) {
        self.last
            .store(unix_secs, std::sync::atomic::Ordering::Relaxed);
        metrics::set_watcher_last_tick(unix_secs as f64);
    }

    /// Unix seconds of the last beat; 0 if the watcher hasn't started.
    pub fn last_beat(&self) -> i64 {
        self.last.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn stale_after_secs(&self) -> u64 {
        self.stale_after.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn set_stale_after(&self, limit: std::time::Duration) {
        self.stale_after
            .store(limit.as_secs(), std::sync::atomic::Ordering::Relaxed);
    }

    /// Raise the staleness limit to at least `floor`, unless the check is
    /// off: a limit below the longest stage would restart a watcher that is
    /// only busy. Returns the limit now in force.
    pub fn raise_stale_after_to(&self, floor: std::time::Duration) -> u64 {
        let current = self.stale_after_secs();
        if current == 0 || current >= floor.as_secs() {
            return current;
        }
        tracing::info!(
            configured_secs = current,
            effective_secs = floor.as_secs(),
            "DECKWATCH_WATCHER_STALE_AFTER is shorter than the longest watcher stage allows; using the stage limit plus a minute"
        );
        self.set_stale_after(floor);
        floor.as_secs()
    }

    pub fn check(&self, now_unix_secs: i64) -> WatcherHealth {
        let last = self.last_beat();
        if last == 0 {
            return WatcherHealth::NotStarted;
        }
        let limit_secs = self.stale_after_secs();
        if limit_secs == 0 {
            return WatcherHealth::Unchecked;
        }
        let age_secs = (now_unix_secs - last).max(0);
        if age_secs as u64 > limit_secs {
            WatcherHealth::Stale {
                age_secs,
                limit_secs,
            }
        } else {
            WatcherHealth::Healthy { age_secs }
        }
    }
}

static HEARTBEAT: Heartbeat = Heartbeat::new(DEFAULT_WATCHER_STALE_AFTER_SECS);

/// The process's watcher heartbeat.
pub fn heartbeat() -> &'static Heartbeat {
    &HEARTBEAT
}

pub async fn run_poller(state: AppState) {
    use stage_limits as limits;

    let mut interval = tokio::time::interval(std::time::Duration::from_secs(10));
    let mut pending_interval = tokio::time::interval(std::time::Duration::from_secs(30));
    let mut gauge_interval = tokio::time::interval(std::time::Duration::from_secs(60));
    // After a slow or timed-out stage, carry on at the normal cadence rather
    // than firing every missed tick back to back.
    for i in [&mut interval, &mut pending_interval, &mut gauge_interval] {
        i.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    }
    let outbound = crate::outbound::global();
    let git_http = outbound.client(crate::outbound::Purpose::Git);
    let registry_http = outbound.client(crate::outbound::Purpose::Registry);
    let mut plugin_field_sweep = PluginFieldSweep::default();
    let mut otel_sweep = crate::otel_inject::Sweep::default();
    let call_timeout = state.plugin_telemetry.call_timeout();
    let plugin_limit = limits::plugin_stage(call_timeout);

    let heartbeat = heartbeat();
    heartbeat.raise_stale_after_to(
        limits::longest_between_beats(call_timeout) + std::time::Duration::from_secs(60),
    );
    heartbeat.beat();

    // Every phase runs under `guarded`: this one task does all GitOps
    // polling, build monitoring and plugin reconciliation, so a panic or a
    // time-out in one phase is logged and skips that phase for this cycle
    // instead of ending or wedging the task (its JoinHandle isn't watched).
    // The heartbeat after each phase lets /api/healthz notice a wedged loop.
    loop {
        tokio::select! {
            _ = interval.tick() => {
                let cycle_start = Instant::now();

                if let Some(Err(e)) =
                    guarded("poll_cycle", limits::POLL_CYCLE, poll_cycle(&state, &git_http)).await
                {
                    tracing::error!(error = %e, "watcher poll cycle failed");
                }
                heartbeat.beat();

                if let Some(Err(e)) = guarded(
                    "monitor_builds",
                    limits::MONITOR_BUILDS,
                    monitor_builds(&state, &registry_http),
                )
                .await
                {
                    tracing::error!(error = %e, "watcher build monitor failed");
                }
                heartbeat.beat();

                guarded(
                    "reconcile_application_plugins",
                    plugin_limit,
                    reconcile_application_plugins(&state, &mut plugin_field_sweep),
                )
                .await;
                heartbeat.beat();

                guarded(
                    "reconcile_otel_injection",
                    limits::OTEL_INJECTION,
                    crate::otel_inject::reconcile(&state, &mut otel_sweep),
                )
                .await;
                heartbeat.beat();

                metrics::record_gitops_poll_duration(cycle_start.elapsed().as_secs_f64());
            }
            _ = pending_interval.tick() => {
                guarded(
                    "reconcile_pending_resources",
                    plugin_limit,
                    reconcile_pending_resources(&state),
                )
                .await;
                heartbeat.beat();
            }
            _ = gauge_interval.tick() => {
                // Update resource gauges on a slower cadence (best-effort; errors are
                // logged, not fatal). Running this every 60 s instead of every 10 s
                // cuts cluster-wide LIST calls by 6×.
                guarded(
                    "update_resource_gauges",
                    limits::RESOURCE_GAUGES,
                    update_resource_gauges(&state),
                )
                .await;
                heartbeat.beat();
            }
        }
    }
}

/// Run `fut`, one phase of a watcher cycle (or one deployment's git check),
/// for at most `limit`. If it panics or runs out of time, log that as an
/// error naming the phase and return `None`, so the caller carries on with
/// the next phase or cycle. A timed-out phase is dropped at the await it was
/// stuck on and starts over next cycle.
async fn guarded<F: std::future::Future>(
    phase: &'static str,
    limit: std::time::Duration,
    fut: F,
) -> Option<F::Output> {
    use futures::FutureExt as _;
    let fut = std::panic::AssertUnwindSafe(fut).catch_unwind();
    match tokio::time::timeout(limit, fut).await {
        Ok(Ok(output)) => Some(output),
        Ok(Err(panic)) => {
            tracing::error!(
                phase,
                panic = %panic_message(panic.as_ref()),
                "watcher phase panicked; skipping it this cycle"
            );
            None
        }
        Err(_elapsed) => {
            tracing::error!(
                phase,
                limit_secs = limit.as_secs_f64(),
                "watcher phase timed out; skipping it this cycle"
            );
            None
        }
    }
}

/// The message of a panic payload, cut to 512 bytes (it can quote the data
/// that caused it).
fn panic_message(panic: &(dyn std::any::Any + Send)) -> &str {
    let message = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("(panic payload is not a string)");
    let mut end = message.len().min(512);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    &message[..end]
}

async fn poll_cycle(state: &AppState, http: &reqwest::Client) -> anyhow::Result<()> {
    // Query all gitops configs from the database instead of scanning
    // deployment annotations.
    let configs = gitops_configs::Entity::find().all(&state.db).await?;
    // Load settings once for the entire poll cycle to avoid a per-config DB
    // round-trip inside check_and_build / trigger_build.
    let settings = crate::handlers::settings::load_settings_from_db(state).await;

    for config in configs.iter() {
        // Parse application_id as "{ns}/{name}".
        let (ns, dep_name) = match config.application_id.split_once('/') {
            Some(pair) => pair,
            None => {
                tracing::warn!(
                    application_id = %config.application_id,
                    "invalid application_id format, expected 'namespace/name'"
                );
                continue;
            }
        };

        // Respect namespace restrictions.
        if !state.is_namespace_allowed(ns) {
            continue;
        }

        // Skip if already building.
        if config.last_build_status.as_deref() == Some("building") {
            continue;
        }

        // Guarded per deployment too: one repository's bad response must not
        // stop the others from being polled.
        let check = check_and_build(state, http, ns, dep_name, config, &settings);
        let outcome = guarded("git_check", stage_limits::GIT_CHECK, check).await;
        heartbeat().beat();
        if let Some(Err(e)) = outcome {
            tracing::warn!(
                deployment = %dep_name,
                namespace = %ns,
                error = %e,
                "git check failed"
            );
        }
    }

    Ok(())
}

async fn check_and_build(
    state: &AppState,
    http: &reqwest::Client,
    ns: &str,
    dep_name: &str,
    config: &gitops_configs::Model,
    settings: &crate::handlers::settings::DeckwatchSettings,
) -> anyhow::Result<()> {
    let repo_url = &config.repo_url;
    let branch = &config.branch;
    // Resolve the git token. Shared token_secret takes priority over any
    // per-app encrypted_token so that switching from per-app to shared
    // tokens works even if a stale encrypted_token row remains. The source
    // decides which GitHub API host the token may be sent to.
    let (token, token_source) = if !config.token_secret.is_empty() {
        // Shared token from settings (looked up by name). Settings were already
        // loaded once by poll_cycle so no additional DB round-trip is needed.
        // resolve_token tries encrypted_token first, then falls back to
        // reading the k8s secret (secret_name/namespace) — same as plugins.rs.
        crate::plugins::resolve_git_token(&config.token_secret, settings, state)
            .await
            .unwrap_or_else(|| (String::new(), CredentialSource::Stored(None)))
    } else if let Some(encrypted) = config.encrypted_token.as_deref() {
        // Per-app encrypted token (stored on the gitops config itself), bound
        // to the GitHub API host recorded when it was saved.
        (
            crate::crypto::decrypt(&state.encryption_key, encrypted).unwrap_or_default(),
            CredentialSource::Stored(parse_token_binding(config.token_binding.as_deref())),
        )
    } else {
        (String::new(), CredentialSource::Stored(None))
    };
    let token_label = if config.token_secret.is_empty() {
        "per-application git token".to_string()
    } else {
        format!("git token '{}'", config.token_secret)
    };

    let auth_user = resolve_git_auth_user(&config.git_auth_user, repo_url);

    let remote_sha: String = check_remote_head(http, repo_url, branch, &token, &auth_user).await?;
    let last_sha = config.last_commit_sha.as_deref().unwrap_or("");

    if remote_sha == last_sha {
        return Ok(());
    }

    let short_sha = abbreviate_sha(&remote_sha);

    let include_paths: Vec<&str> = if config.include_paths.is_empty() {
        vec![]
    } else {
        config.include_paths.split(',').collect()
    };
    let exclude_paths: Vec<&str> = if config.exclude_paths.is_empty() {
        vec![]
    } else {
        config.exclude_paths.split(',').collect()
    };

    if (!include_paths.is_empty() || !exclude_paths.is_empty()) && !last_sha.is_empty() {
        let token = GitHubToken {
            token: &token,
            label: &token_label,
            source: &token_source,
        };
        let endpoints = settings.endpoints.clone().unwrap_or_default();
        if let Some(changed) = github_changed_files(
            http,
            &endpoints,
            &crate::outbound::global().policy(),
            repo_url,
            token,
            last_sha,
            &remote_sha,
        )
        .await
        {
            let dominated_by_excludes = !changed.iter().any(|f| {
                let included =
                    include_paths.is_empty() || include_paths.iter().any(|p| f.starts_with(p));
                let excluded = exclude_paths.iter().any(|p| f.starts_with(p));
                included && !excluded
            });
            if dominated_by_excludes {
                tracing::info!(
                    deployment = %dep_name,
                    commit = %short_sha,
                    "skipping build: no included paths changed"
                );
                // Update the DB row with the new commit SHA (skip build).
                update_gitops_config_field(&state.db, &config.application_id, |active| {
                    active.last_commit_sha = Set(Some(remote_sha.clone()));
                    active.updated_at = Set(now_utc());
                })
                .await?;
                return Ok(());
            }
        }
    }

    tracing::info!(
        deployment = %dep_name,
        namespace = %ns,
        commit = %short_sha,
        "new commit detected, triggering build"
    );

    // We still need the Deployment object for trigger_build (Kaniko Job
    // creation needs the dep name). Fetch it from K8s.
    let dep_api = state.deployments_api(ns)?;
    let dep = dep_api.get(dep_name).await?;

    let job_name: String =
        trigger_build(state, ns, &dep, &remote_sha, &token, &auth_user, settings).await?;
    // Counter incremented once per build kickoff; success/failure is recorded
    // later in monitor_builds when the Job completes.
    metrics::record_gitops_build(ns, dep_name, "started");

    // Update the gitops_configs row with build status.
    let now = now_utc();
    update_gitops_config_field(&state.db, &config.application_id, |active| {
        active.last_commit_sha = Set(Some(remote_sha.clone()));
        active.last_build_status = Set(Some("building".to_string()));
        active.last_build_job = Set(Some(job_name.clone()));
        active.last_build_time = Set(Some(now));
        active.last_build_error = Set(None);
        active.updated_at = Set(now);
    })
    .await?;

    // Ensure the application row exists before FK insert.
    if let Err(e) = crate::db::ensure_application(&state.db, ns, dep_name).await {
        tracing::warn!(error = %e, "failed to ensure application row");
    }

    // Persist the build in the builds table so history survives Job TTL cleanup.
    if let Err(e) = record_build_started(
        &state.db,
        &config.application_id,
        &job_name,
        &remote_sha,
        short_sha,
        now,
    )
    .await
    {
        tracing::warn!(error = %e, "failed to record build row in database");
    }

    Ok(())
}

/// Status of a `builds` row whose build was replaced by a newer one for the
/// same application before it finished. Terminal: `monitor_builds` follows
/// only `gitops_configs.last_build_job`, so nothing would ever finish it.
pub const BUILD_STATUS_SUPERSEDED: &str = "superseded";

/// Record in the `builds` table that `job_name` started building.
///
/// * Any other build of the application still `building` is marked
///   [`BUILD_STATUS_SUPERSEDED`]: starting this build overwrites
///   `gitops_configs.last_build_job`, so those rows would stay `building`
///   for good.
/// * The row for `job_name` is inserted, or reset if it exists. Job names
///   come from the commit, so building the same commit again reuses the name,
///   and a plain insert failed on `idx_builds_job_name`.
///
/// Returns how many rows were superseded.
pub(crate) async fn record_build_started(
    db: &sea_orm::DatabaseConnection,
    application_id: &str,
    job_name: &str,
    commit_sha: &str,
    image_tag: &str,
    now: DateTimeUtc,
) -> Result<u64, sea_orm::DbErr> {
    use sea_orm::sea_query::{Expr, OnConflict};

    let superseded = builds::Entity::update_many()
        .col_expr(builds::Column::Status, Expr::value(BUILD_STATUS_SUPERSEDED))
        .col_expr(builds::Column::CompletedAt, Expr::value(Some(now)))
        .col_expr(
            builds::Column::ErrorMessage,
            Expr::value(Some(format!("superseded by {job_name}"))),
        )
        .filter(builds::Column::ApplicationId.eq(application_id))
        .filter(builds::Column::Status.eq("building"))
        .filter(builds::Column::JobName.ne(job_name))
        .exec(db)
        .await?
        .rows_affected;

    let row = builds::ActiveModel {
        id: Set(uuid::Uuid::new_v4().to_string()),
        application_id: Set(application_id.to_string()),
        job_name: Set(job_name.to_string()),
        commit_sha: Set(commit_sha.to_string()),
        image_tag: Set(image_tag.to_string()),
        status: Set("building".to_string()),
        started_at: Set(Some(now)),
        completed_at: Set(None),
        error_message: Set(None),
        build_log: Set(None),
        created_at: Set(now),
    };
    // An existing row keeps its id and created_at; everything describing the
    // run starts over.
    builds::Entity::insert(row)
        .on_conflict(
            OnConflict::column(builds::Column::JobName)
                .update_columns([
                    builds::Column::ApplicationId,
                    builds::Column::CommitSha,
                    builds::Column::ImageTag,
                    builds::Column::Status,
                    builds::Column::StartedAt,
                    builds::Column::CompletedAt,
                    builds::Column::ErrorMessage,
                    builds::Column::BuildLog,
                ])
                .to_owned(),
        )
        .exec(db)
        .await?;

    Ok(superseded)
}

/// Resolve the HTTP Basic auth username for git operations. If the user
/// configured an explicit value, use it. Otherwise auto-detect from the
/// repo hostname: `oauth2` for GitLab, `x-access-token` for GitHub,
/// `x-token-auth` for Bitbucket, `oauth2` as the fallback.
pub fn resolve_git_auth_user(configured: &str, repo_url: &str) -> String {
    if !configured.is_empty() {
        return configured.to_string();
    }
    let host = repo_url
        .strip_prefix("https://")
        .or_else(|| repo_url.strip_prefix("http://"))
        .and_then(|s| s.split('/').next())
        .unwrap_or("");
    if host.contains("github.com") || host.contains("github.") {
        "x-access-token".to_string()
    } else if host.contains("bitbucket.org") || host.contains("bitbucket.") {
        "x-token-auth".to_string()
    } else {
        "oauth2".to_string()
    }
}

pub async fn check_remote_head(
    http: &reqwest::Client,
    repo_url: &str,
    branch: &str,
    token: &str,
    auth_user: &str,
) -> anyhow::Result<String> {
    let url = format!(
        "{}/info/refs?service=git-upload-pack",
        repo_url.trim_end_matches('/')
    );

    let mut request = http.get(&url);
    if !token.is_empty() {
        let creds = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            format!("{auth_user}:{token}"),
        );
        request = request.header("Authorization", format!("Basic {creds}"));
    }

    let resp = request
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("{}", crate::outbound::error_chain(&e)))?
        .error_for_status()?
        .text()
        .await?;

    parse_ref_sha(&resp, branch)
}

/// The commit `refs/heads/{branch}` points to in a git ref advertisement
/// (`info/refs`). Each line is an optional pkt-line length (two of them on
/// the line after a flush), a 40-digit hex SHA, a space and the ref name,
/// and on the first line a NUL and the capabilities.
///
/// The ref name must match exactly, so a branch whose name merely contains
/// `refs/heads/{branch}` can't stand in for it. The SHA is checked as bytes:
/// the response comes from whatever server the repo URL names, and nothing
/// in it may make this panic.
fn parse_ref_sha(resp: &str, branch: &str) -> anyhow::Result<String> {
    let target_ref = format!("refs/heads/{branch}");
    for line in resp.split('\n') {
        let line = line.split('\0').next().unwrap_or_default();
        let Some((left, name)) = line.trim_end_matches('\r').rsplit_once([' ', '\t']) else {
            continue;
        };
        if name != target_ref {
            continue;
        }
        let left = left.as_bytes();
        let Some(prefix_len) = left.len().checked_sub(40) else {
            continue;
        };
        let (prefix, sha) = left.split_at(prefix_len);
        // Before the SHA: nothing (plain format), or one or two pkt-line lengths.
        let prefix_ok =
            matches!(prefix.len(), 0 | 4 | 8) && prefix.iter().all(u8::is_ascii_hexdigit);
        if prefix_ok && sha.iter().all(u8::is_ascii_hexdigit) {
            return Ok(String::from_utf8_lossy(sha).into_owned());
        }
    }
    anyhow::bail!("branch '{branch}' not found in remote refs")
}

/// The stored binding of a per-application git token (`None` for tokens
/// saved before bindings existed, which are bound to the defaults).
pub fn parse_token_binding(raw: Option<&str>) -> Option<EndpointBinding> {
    raw.and_then(|s| serde_json::from_str(s).ok())
}

/// Files changed between `base` and `head` when `repo_url` is hosted on the
/// configured GitHub web host, via the configured GitHub API. `None` when the
/// repo is not on GitHub or the lookup fails (the caller then builds without
/// path filtering). The token is only sent if its binding matches the API
/// host.
pub async fn github_changed_files(
    http: &reqwest::Client,
    endpoints: &EndpointSettings,
    policy: &EndpointPolicy,
    repo_url: &str,
    token: GitHubToken<'_>,
    base: &str,
    head: &str,
) -> Option<Vec<String>> {
    let web = endpoints.resolve(EndpointId::GithubWeb, policy).ok()?;
    let (owner, repo) = crate::outbound::github::repo_on_host(repo_url, &web)?;
    let api = match endpoints.resolve(EndpointId::GithubApi, policy) {
        Ok(api) => api,
        Err(e) => {
            tracing::warn!(error = %e, "invalid GitHub API endpoint; skipping path filter");
            return None;
        }
    };
    match crate::outbound::github::compare_files(http, &api, &owner, &repo, base, head, Some(token))
        .await
    {
        Ok(files) => Some(files),
        Err(e) => {
            tracing::warn!(
                repo = %crate::redact::url(repo_url),
                error = %e,
                "GitHub compare failed; skipping path filter"
            );
            None
        }
    }
}

pub async fn trigger_build_public(
    state: &AppState,
    ns: &str,
    dep: &Deployment,
    commit_sha: &str,
    token: &str,
) -> anyhow::Result<String> {
    let config = {
        let app_id = format!("{ns}/{}", dep.name_any());
        gitops_configs::Entity::find()
            .filter(gitops_configs::Column::ApplicationId.eq(&app_id))
            .one(&state.db)
            .await?
            .ok_or_else(|| anyhow::anyhow!("no gitops config found for {app_id}"))?
    };
    let auth_user = resolve_git_auth_user(&config.git_auth_user, &config.repo_url);
    let settings = crate::handlers::settings::load_settings_from_db(state).await;
    trigger_build(state, ns, dep, commit_sha, token, &auth_user, &settings).await
}

/// Compiled-in fallback used when no `build_architectures` are configured
/// in settings or when all entries are disabled.
const DEFAULT_BUILD_ARCHES: &[(&str, &str)] = &[("linux/amd64", "amd64"), ("linux/arm64", "arm64")];

/// Resolve the list of (platform, arch) pairs to build from settings.
/// Falls back to `DEFAULT_BUILD_ARCHES` when the list is empty or fully disabled.
fn resolve_build_arches(
    settings: &crate::handlers::settings::DeckwatchSettings,
) -> Vec<(String, String)> {
    let enabled: Vec<(String, String)> = settings
        .build_architectures
        .iter()
        .filter(|a| a.enabled)
        .map(|a| (a.platform.clone(), a.arch.clone()))
        .collect();
    if enabled.is_empty() {
        tracing::warn!("no build architectures enabled in settings; using compiled-in defaults");
        DEFAULT_BUILD_ARCHES
            .iter()
            .map(|&(p, a)| (p.to_string(), a.to_string()))
            .collect()
    } else {
        enabled
    }
}

/// Build a `NodeAffinity` that forces a pod onto a node with the given
/// architecture (e.g. `amd64` or `arm64`).
fn arch_node_affinity(arch: &str) -> k8s_openapi::api::core::v1::Affinity {
    k8s_openapi::api::core::v1::Affinity {
        node_affinity: Some(NodeAffinity {
            required_during_scheduling_ignored_during_execution: Some(NodeSelector {
                node_selector_terms: vec![NodeSelectorTerm {
                    match_expressions: Some(vec![NodeSelectorRequirement {
                        key: "kubernetes.io/arch".to_string(),
                        operator: "In".to_string(),
                        values: Some(vec![arch.to_string()]),
                    }]),
                    ..Default::default()
                }],
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Resolve the Kaniko push destination, rewriting the public registry URL to
/// the in-cluster URL when the internal registry is configured.
fn resolve_kaniko_destination(state: &AppState, oci_repo: &str) -> String {
    rewrite_registry_url(
        state.registry_internal_url.as_deref(),
        state.registry_public_url.as_deref(),
        oci_repo,
    )
}

/// Pure helper: rewrite `oci_repo` from public to internal URL when both are
/// configured and `oci_repo` matches the public prefix.
fn rewrite_registry_url(
    internal_url: Option<&str>,
    public_url: Option<&str>,
    oci_repo: &str,
) -> String {
    match (internal_url, public_url) {
        (Some(internal), Some(public)) if oci_repo.starts_with(public) => {
            oci_repo.replacen(public, internal, 1)
        }
        _ => oci_repo.to_string(),
    }
}

/// Return `true` when Kaniko and crane must reach `kaniko_destination` over
/// plain HTTP (`--insecure-registry` and `--insecure`).
fn is_plain_http_registry(state: &AppState, kaniko_destination: &str) -> bool {
    check_plain_http_registry(
        state.registry_internal_url.as_deref(),
        state.registry_public_url.as_deref(),
        kaniko_destination,
    )
}

/// Pure helper: whether `destination` is on a registry address that serves
/// plain HTTP.
///
/// The embedded registry serves plain HTTP itself, so that's true for the
/// internal URL (the in-cluster address Kaniko pushes to) and for a public
/// URL that is in-cluster or local too, like the chart's default
/// `<release>-registry.<namespace>.svc.cluster.local:5000`. Any other public
/// URL is a hostname behind an ingress, served over HTTPS.
///
/// Marking an HTTPS registry insecure isn't harmless. go-containerregistry
/// then pings `http://` as well when `https://` is slow to answer, and uses
/// whichever answers first. If the ingress redirects HTTP to HTTPS and
/// `http://` wins, Go re-sends the blob upload `POST` as a `GET`, and the
/// push fails with `NAME_UNKNOWN: unknown route` (#419).
fn check_plain_http_registry(
    internal_url: Option<&str>,
    public_url: Option<&str>,
    destination: &str,
) -> bool {
    if internal_url.is_some_and(|url| is_on_registry(destination, url)) {
        return true;
    }
    public_url.is_some_and(|url| is_on_registry(destination, url) && is_cluster_local_host(url))
}

/// Whether the image or repository reference `reference` is on the registry
/// at `registry_url`: equal to it, or below it at a `/`.
fn is_on_registry(reference: &str, registry_url: &str) -> bool {
    let registry_url = registry_url.trim_end_matches('/');
    !registry_url.is_empty()
        && reference
            .strip_prefix(registry_url)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether the host of `registry_url` (`host[:port][/path]`) is only
/// reachable in the cluster or on the node: a Service name (a single label,
/// or ending in `.svc` or `.cluster.local`), `localhost`, or an IP address.
fn is_cluster_local_host(registry_url: &str) -> bool {
    let without_scheme = registry_url
        .split_once("://")
        .map_or(registry_url, |(_scheme, rest)| rest);
    let authority = without_scheme.split('/').next().unwrap_or_default();
    let host = match authority.strip_prefix('[') {
        // [IPv6]:port
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => authority
            .rsplit_once(':')
            .map_or(authority, |(host, _port)| host),
    };
    let host = host.to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || host.parse::<std::net::IpAddr>().is_ok()
        || !host.contains('.')
        || host.ends_with(".svc")
        || host.ends_with(".cluster.local")
}

/// Base URL for checking that a pushed image can be pulled: the internal URL
/// when one is set (in-cluster, and it avoids hairpin NAT), otherwise the
/// public URL. Plain HTTP for the internal URL and for a cluster-local public
/// URL, HTTPS for any other public URL. A URL that names its scheme keeps it.
fn registry_check_base_url(internal_url: Option<&str>, public_url: Option<&str>) -> Option<String> {
    let (url, internal) = match (internal_url, public_url) {
        (Some(url), _) => (url, true),
        (None, Some(url)) => (url, false),
        (None, None) => return None,
    };
    let url = url.trim_end_matches('/');
    if url.starts_with("http://") || url.starts_with("https://") {
        return Some(url.to_string());
    }
    let scheme = if internal || is_cluster_local_host(url) {
        "http"
    } else {
        "https"
    };
    Some(format!("{scheme}://{url}"))
}

/// Create a Kubernetes Job and wait for any prior Job with the same name to
/// be cleaned up (retries up to 5 times on 409 AlreadyExists).
async fn create_job_with_cleanup(jobs_api: &Api<Job>, job: &Job) -> anyhow::Result<()> {
    let job_name = job.metadata.name.as_deref().unwrap_or("unknown");

    // Clean up any existing job with the same name. Use background
    // propagation and retry the create if the old object is still
    // finalizing (409 AlreadyExists).
    let dp = kube::api::DeleteParams {
        propagation_policy: Some(kube::api::PropagationPolicy::Background),
        ..Default::default()
    };
    let _ = jobs_api.delete(job_name, &dp).await;

    let mut attempts = 0;
    loop {
        match jobs_api.create(&PostParams::default(), job).await {
            Ok(_) => break,
            Err(kube::Error::Api(e)) if e.code == 409 && attempts < 5 => {
                attempts += 1;
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Trigger a multi-architecture build.
///
/// Creates one Kaniko Job per architecture (amd64, arm64), each pinned to a
/// node of the matching architecture via node affinity. Each job pushes to
/// an arch-suffixed tag (e.g. `:abc1234-amd64`). When all arch jobs succeed,
/// `monitor_builds` creates a manifest-assembly Job that uses `crane` to
/// combine them into a single manifest list at the canonical tag (`:abc1234`).
///
/// Returns the "build group" job name prefix used to track all related jobs.
/// The individual per-arch jobs are named `{prefix}-{arch}` and the manifest
/// job is named `{prefix}-manifest`.
async fn trigger_build(
    state: &AppState,
    ns: &str,
    dep: &Deployment,
    commit_sha: &str,
    token: &str,
    auth_user: &str,
    settings: &crate::handlers::settings::DeckwatchSettings,
) -> anyhow::Result<String> {
    let dep_name = dep.name_any();
    let short_sha = abbreviate_sha(commit_sha);
    let job_name = format!("{dep_name}-build-{short_sha}");

    // Read config from the database.
    let app_id = format!("{ns}/{dep_name}");
    let config = gitops_configs::Entity::find()
        .filter(gitops_configs::Column::ApplicationId.eq(&app_id))
        .one(&state.db)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no gitops config found for {app_id}"))?;

    let repo_url = &config.repo_url;
    let branch = &config.branch;
    let dockerfile = &config.dockerfile_path;
    let context = &config.docker_context;
    let oci_repo = &config.oci_repository;

    let kaniko_destination = resolve_kaniko_destination(state, oci_repo);

    let repo_no_scheme = repo_url
        .strip_prefix("https://")
        .or_else(|| repo_url.strip_prefix("http://"))
        .unwrap_or(repo_url);

    let kaniko_context = if token.is_empty() {
        format!("git://{repo_no_scheme}#refs/heads/{branch}")
    } else {
        format!("git://{auth_user}:{token}@{repo_no_scheme}#refs/heads/{branch}")
    };

    let plain_http = is_plain_http_registry(state, &kaniko_destination);
    let registry_host = kaniko_destination.split('/').next().unwrap_or("");

    let jobs_api = state.jobs_api(ns)?;

    // Resolve architectures and build config from the pre-loaded settings.
    let build_arches = resolve_build_arches(settings);
    let bs = &settings.build_settings;
    let single_arch = build_arches.len() == 1;

    // Create one Kaniko Job per target architecture.
    for (platform, arch) in &build_arches {
        let arch_job_name = format!("{job_name}-{arch}");
        let arch_tag = if single_arch {
            short_sha.to_string()
        } else {
            format!("{short_sha}-{arch}")
        };

        let mut args = vec![
            format!("--dockerfile={dockerfile}"),
            format!("--context={kaniko_context}"),
            format!("--destination={kaniko_destination}:{arch_tag}"),
            format!("{}={platform}", bs.platform_flag),
            format!("--snapshot-mode={}", bs.snapshot_mode),
        ];

        if bs.cache_enabled {
            args.push("--cache=true".to_string());
        }

        if plain_http && !registry_host.is_empty() {
            args.push(format!("--insecure-registry={registry_host}"));
        }

        if context != "." {
            args.push(format!("--context-sub-path={context}"));
        }

        for extra in &bs.extra_kaniko_args {
            args.push(extra.clone());
        }

        let mut labels = BTreeMap::new();
        labels.insert("deckwatch.io/build".to_string(), "true".to_string());
        labels.insert("deckwatch.io/deployment".to_string(), dep_name.clone());
        labels.insert("deckwatch.io/build-group".to_string(), job_name.clone());
        labels.insert("deckwatch.io/build-arch".to_string(), arch.to_string());

        let job = Job {
            metadata: ObjectMeta {
                name: Some(arch_job_name.clone()),
                namespace: Some(ns.to_string()),
                labels: Some(labels.clone()),
                ..Default::default()
            },
            spec: Some(JobSpec {
                ttl_seconds_after_finished: Some(bs.job_ttl_seconds),
                backoff_limit: Some(bs.kaniko_backoff_limit),
                template: PodTemplateSpec {
                    metadata: Some(ObjectMeta {
                        labels: Some(labels),
                        ..Default::default()
                    }),
                    spec: Some(PodSpec {
                        restart_policy: Some("Never".to_string()),
                        affinity: Some(arch_node_affinity(arch)),
                        containers: vec![Container {
                            name: "kaniko".to_string(),
                            image: Some(bs.kaniko_image.clone()),
                            args: Some(args),
                            env: if token.is_empty() {
                                None
                            } else {
                                Some(vec![
                                    EnvVar {
                                        name: "GIT_USERNAME".to_string(),
                                        value: Some(auth_user.to_string()),
                                        ..Default::default()
                                    },
                                    EnvVar {
                                        name: "GIT_PASSWORD".to_string(),
                                        value: Some(token.to_string()),
                                        ..Default::default()
                                    },
                                ])
                            },
                            ..Default::default()
                        }],
                        ..Default::default()
                    }),
                },
                ..Default::default()
            }),
            ..Default::default()
        };

        create_job_with_cleanup(&jobs_api, &job).await?;

        tracing::info!(
            deployment = %dep_name,
            arch = %arch,
            job = %arch_job_name,
            "created kaniko build job for architecture"
        );
    }

    Ok(job_name)
}

/// Create the manifest-assembly Job that combines per-architecture images
/// into a single OCI manifest list using `crane`. This runs after all
/// per-arch Kaniko jobs succeed.
///
/// The Job uses `gcr.io/go-containerregistry/crane:latest` which is the
/// official image for the `crane` CLI tool.
async fn create_manifest_job(
    state: &AppState,
    ns: &str,
    dep_name: &str,
    build_group: &str,
    short_sha: &str,
    settings: &crate::handlers::settings::DeckwatchSettings,
) -> anyhow::Result<String> {
    let app_id = format!("{ns}/{dep_name}");
    let config = gitops_configs::Entity::find()
        .filter(gitops_configs::Column::ApplicationId.eq(&app_id))
        .one(&state.db)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no gitops config found for {app_id}"))?;

    let oci_repo = &config.oci_repository;
    let kaniko_destination = resolve_kaniko_destination(state, oci_repo);
    let plain_http = is_plain_http_registry(state, &kaniko_destination);

    let manifest_job_name = format!("{build_group}-manifest");

    // Build the list of arch-specific image refs to combine using the
    // pre-loaded settings passed in by the caller.
    let build_arches = resolve_build_arches(settings);
    let bs = &settings.build_settings;
    let arch_refs: Vec<String> = build_arches
        .iter()
        .map(|(_, arch)| format!("{kaniko_destination}:{short_sha}-{arch}"))
        .collect();

    let manifest_tag = format!("{kaniko_destination}:{short_sha}");

    let mut crane_args: Vec<String> = vec!["index".to_string(), "append".to_string()];

    crane_args.push("--flatten".to_string());

    for img_ref in &arch_refs {
        crane_args.push("--manifest".to_string());
        crane_args.push(img_ref.clone());
    }
    crane_args.push("--tag".to_string());
    crane_args.push(manifest_tag.clone());

    if plain_http {
        crane_args.push("--insecure".to_string());
    }

    tracing::debug!(
        deployment = %dep_name,
        crane_args = ?crane_args,
        "crane manifest assembly command"
    );

    let mut labels = BTreeMap::new();
    labels.insert("deckwatch.io/build".to_string(), "true".to_string());
    labels.insert("deckwatch.io/deployment".to_string(), dep_name.to_string());
    labels.insert(
        "deckwatch.io/build-group".to_string(),
        build_group.to_string(),
    );
    labels.insert(
        "deckwatch.io/build-phase".to_string(),
        "manifest".to_string(),
    );

    let job = Job {
        metadata: ObjectMeta {
            name: Some(manifest_job_name.clone()),
            namespace: Some(ns.to_string()),
            labels: Some(labels.clone()),
            ..Default::default()
        },
        spec: Some(JobSpec {
            ttl_seconds_after_finished: Some(bs.job_ttl_seconds),
            backoff_limit: Some(bs.crane_backoff_limit),
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(labels),
                    ..Default::default()
                }),
                spec: Some(PodSpec {
                    restart_policy: Some("Never".to_string()),
                    containers: vec![Container {
                        name: "crane".to_string(),
                        image: Some(bs.crane_image.clone()),
                        args: Some(crane_args),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
            },
            ..Default::default()
        }),
        ..Default::default()
    };

    let jobs_api = state.jobs_api(ns)?;
    create_job_with_cleanup(&jobs_api, &job).await?;

    tracing::info!(
        deployment = %dep_name,
        job = %manifest_job_name,
        "created manifest assembly job"
    );

    Ok(manifest_job_name)
}

/// Status of a multi-arch build group's constituent jobs.
#[derive(Debug)]
enum BuildGroupStatus {
    /// At least one arch-build is still running.
    InProgress,
    /// All arch-builds succeeded; manifest job has not been created yet.
    ArchesComplete,
    /// The manifest-assembly job is still running.
    ManifestInProgress,
    /// The manifest-assembly job succeeded — the build is done.
    ManifestComplete,
    /// At least one job (arch-build or manifest) has failed.
    Failed(String),
}

/// Examine all Jobs in `ns` that belong to the given `build_group` label
/// and determine the aggregate status.
async fn check_build_group_status(
    jobs_api: &Api<Job>,
    build_group: &str,
) -> anyhow::Result<BuildGroupStatus> {
    let lp = ListParams::default().labels(&format!("deckwatch.io/build-group={build_group}"));
    let jobs = jobs_api.list(&lp).await?;

    let mut arch_total = 0;
    let mut arch_succeeded = 0;
    let mut arch_failed = 0;
    let mut manifest_exists = false;
    let mut manifest_succeeded = false;
    let mut manifest_failed = false;

    for job in jobs.iter() {
        let labels = job.metadata.labels.as_ref();
        let is_manifest = labels
            .and_then(|l| l.get("deckwatch.io/build-phase"))
            .map(|v| v == "manifest")
            .unwrap_or(false);

        let status = job.status.as_ref();
        let succeeded = status.and_then(|s| s.succeeded).unwrap_or(0);
        let failed = status.and_then(|s| s.failed).unwrap_or(0);

        if is_manifest {
            manifest_exists = true;
            if succeeded > 0 {
                manifest_succeeded = true;
            } else if failed > 0 {
                manifest_failed = true;
            }
        } else {
            arch_total += 1;
            if succeeded > 0 {
                arch_succeeded += 1;
            } else if failed > 0 {
                arch_failed += 1;
            }
        }
    }

    // Any failure is terminal.
    if arch_failed > 0 {
        return Ok(BuildGroupStatus::Failed(
            "one or more architecture build jobs failed".to_string(),
        ));
    }
    if manifest_failed {
        return Ok(BuildGroupStatus::Failed(
            "manifest assembly job failed".to_string(),
        ));
    }

    // Manifest completed — build is done.
    if manifest_succeeded {
        return Ok(BuildGroupStatus::ManifestComplete);
    }

    // Manifest exists but hasn't finished yet.
    if manifest_exists {
        return Ok(BuildGroupStatus::ManifestInProgress);
    }

    // All architectures done — time to create manifest job.
    if arch_total > 0 && arch_succeeded == arch_total {
        return Ok(BuildGroupStatus::ArchesComplete);
    }

    // Still waiting for arch builds.
    Ok(BuildGroupStatus::InProgress)
}

/// Collect build logs from all arch-build and manifest jobs in a group.
/// Returns a combined log string with per-job headers.
async fn capture_build_group_logs(state: &AppState, ns: &str, build_group: &str) -> Option<String> {
    let jobs_api: Api<Job> = Api::namespaced(state.kube_client.clone(), ns);
    let lp = ListParams::default().labels(&format!("deckwatch.io/build-group={build_group}"));
    let jobs = match jobs_api.list(&lp).await {
        Ok(j) => j,
        Err(_) => return None,
    };

    let mut combined = String::new();
    for job in jobs.iter() {
        let jn = job.metadata.name.as_deref().unwrap_or("unknown");
        if let Some(log) = capture_build_log(state, ns, jn).await {
            if !combined.is_empty() {
                combined.push_str("\n\n");
            }
            combined.push_str(&format!("=== Job: {jn} ===\n"));
            combined.push_str(&log);
        }
    }

    if combined.is_empty() {
        None
    } else {
        // Truncate to MAX_BUILD_LOG_BYTES to keep DB rows reasonable.
        Some(keep_log_tail(combined))
    }
}

/// Clean up all Jobs belonging to a build group.
async fn cleanup_build_group_jobs(jobs_api: &Api<Job>, build_group: &str) {
    let lp = ListParams::default().labels(&format!("deckwatch.io/build-group={build_group}"));
    let dp = kube::api::DeleteParams {
        propagation_policy: Some(kube::api::PropagationPolicy::Background),
        ..Default::default()
    };
    if let Ok(jobs) = jobs_api.list(&lp).await {
        for job in jobs.iter() {
            if let Some(name) = job.metadata.name.as_deref() {
                let _ = jobs_api.delete(name, &dp).await;
            }
        }
    }
}

/// Verify that a newly built image is actually pullable from the registry
/// before patching the deployment. This prevents `ImagePullBackOff` errors
/// when the registry hasn't fully processed the manifest yet.
///
/// The check is only performed for images hosted on the deckwatch-managed
/// registry (internal or public URL). External registries (GHCR, ECR, etc.)
/// are trusted to be available immediately after a successful push.
///
/// Returns `true` if the image is confirmed available or if the check is not
/// applicable (external registry). Returns `false` if the registry returned
/// a non-200 status, indicating the image is not yet ready.
async fn verify_image_available(http: &reqwest::Client, state: &AppState, image_ref: &str) -> bool {
    // Parse the image reference into registry host and name:tag.
    // Expected format: "registry-host/repo/path:tag"
    let (registry_host, repo_and_tag) = match image_ref.split_once('/') {
        Some((host, rest)) if host.contains('.') || host.contains(':') => (host, rest),
        _ => {
            // No recognizable registry host (e.g. library images) -- skip check.
            return true;
        }
    };

    // Only check images on the deckwatch-managed registry.
    let is_managed = [
        state.registry_internal_url.as_deref(),
        state.registry_public_url.as_deref(),
    ]
    .iter()
    .flatten()
    .any(|url| {
        let normalized = url
            .trim_end_matches('/')
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))
            .unwrap_or(url);
        normalized.trim_end_matches('/') == registry_host
    });

    if !is_managed {
        // External registry -- trust the push succeeded.
        return true;
    }

    // Split repo_and_tag into name and tag.
    let (name, tag) = match repo_and_tag.rsplit_once(':') {
        Some((n, t)) => (n, t),
        None => {
            // No tag -- unusual, skip check.
            return true;
        }
    };

    let Some(base_url) = registry_check_base_url(
        state.registry_internal_url.as_deref(),
        state.registry_public_url.as_deref(),
    ) else {
        return true;
    };

    let url = format!("{base_url}/v2/{name}/manifests/{tag}");

    match http.head(&url).send().await {
        Ok(resp) if resp.status().is_success() => {
            tracing::debug!(image = %image_ref, "image verified available in registry");
            true
        }
        Ok(resp) => {
            tracing::warn!(
                image = %image_ref,
                status = %resp.status(),
                "image not yet available in registry, deferring deployment update"
            );
            false
        }
        Err(e) => {
            tracing::warn!(
                image = %image_ref,
                error = %e,
                "failed to verify image availability, deferring deployment update"
            );
            false
        }
    }
}

/// Strip the tag or digest from an image reference, returning only the
/// registry + repository path. Port numbers in the registry host are
/// preserved: "registry:5000/org/app:tag" → "registry:5000/org/app".
fn image_base(image: &str) -> &str {
    // Strip digest first (@sha256:...), then tag after last slash
    // Handles: "registry:5000/org/app:tag" -> "registry:5000/org/app"
    // Handles: "ghcr.io/org/app@sha256:abc" -> "ghcr.io/org/app"
    let without_digest = image.split_once('@').map(|(b, _)| b).unwrap_or(image);
    // Find the last '/' and only strip ':tag' after it
    if let Some(slash_pos) = without_digest.rfind('/') {
        let after_slash = &without_digest[slash_pos..];
        if let Some(colon_pos) = after_slash.find(':') {
            return &without_digest[..slash_pos + colon_pos];
        }
    } else if let Some(colon_pos) = without_digest.find(':') {
        return &without_digest[..colon_pos];
    }
    without_digest
}

/// Patch any CronJobs in `namespace` whose containers share the same base
/// image as `new_image`. Uses the container name as the strategic-merge key.
/// Per-CronJob errors are logged at WARN and do not abort the loop.
async fn sync_cronjob_images(client: &kube::Client, namespace: &str, new_image: &str) {
    use k8s_openapi::api::batch::v1::CronJob;

    let api: Api<CronJob> = Api::namespaced(client.clone(), namespace);
    let cjs = match api.list(&ListParams::default()).await {
        Ok(list) => list,
        Err(e) => {
            tracing::warn!(
                namespace = %namespace,
                error = %e,
                "sync_cronjob_images: failed to list cronjobs"
            );
            return;
        }
    };

    let new_base = image_base(new_image);

    for cj in cjs.iter() {
        let cj_name = match cj.metadata.name.as_deref() {
            Some(n) => n,
            None => continue,
        };

        let containers = cj
            .spec
            .as_ref()
            .and_then(|s| s.job_template.spec.as_ref())
            .and_then(|js| js.template.spec.as_ref())
            .map(|ps| ps.containers.as_slice())
            .unwrap_or(&[]);

        for container in containers {
            let container_image = match container.image.as_deref() {
                Some(img) => img,
                None => continue,
            };

            if image_base(container_image) != new_base {
                continue;
            }

            let container_name = &container.name;
            let patch = serde_json::json!({
                "spec": {
                    "jobTemplate": {
                        "spec": {
                            "template": {
                                "spec": {
                                    "containers": [{
                                        "name": container_name,
                                        "image": new_image
                                    }]
                                }
                            }
                        }
                    }
                }
            });

            match api
                .patch(cj_name, &PatchParams::default(), &Patch::Merge(patch))
                .await
            {
                Ok(_) => {
                    tracing::info!(
                        namespace = %namespace,
                        cronjob = %cj_name,
                        container = %container_name,
                        image = %new_image,
                        "sync_cronjob_images: patched cronjob container image"
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        namespace = %namespace,
                        cronjob = %cj_name,
                        container = %container_name,
                        error = %e,
                        "sync_cronjob_images: failed to patch cronjob"
                    );
                }
            }
        }
    }
}

async fn monitor_builds(state: &AppState, http: &reqwest::Client) -> anyhow::Result<()> {
    // Find all gitops configs that have an active build ("building" status).
    let building_configs = gitops_configs::Entity::find()
        .filter(gitops_configs::Column::LastBuildStatus.eq("building"))
        .all(&state.db)
        .await?;
    // Load settings once up-front so that per-config branches (ArchesComplete,
    // create_manifest_job) do not each pay an extra DB round-trip.
    let settings = crate::handlers::settings::load_settings_from_db(state).await;

    for config in building_configs.iter() {
        let (ns, dep_name) = match config.application_id.split_once('/') {
            Some(pair) => pair,
            None => continue,
        };

        if !state.is_namespace_allowed(ns) {
            continue;
        }

        let build_group = match config.last_build_job.as_deref() {
            Some(j) if !j.is_empty() => j,
            _ => continue,
        };

        let jobs_api: Api<Job> = Api::namespaced(state.kube_client.clone(), ns);

        let group_status = match check_build_group_status(&jobs_api, build_group).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    build_group = %build_group,
                    error = %e,
                    "failed to check build group status"
                );
                continue;
            }
        };

        let now = now_utc();
        let commit_sha = config.last_commit_sha.as_deref().unwrap_or("");
        let short_sha = abbreviate_sha(commit_sha);

        match group_status {
            BuildGroupStatus::InProgress | BuildGroupStatus::ManifestInProgress => {
                // Still waiting -- nothing to do.
                continue;
            }
            BuildGroupStatus::ArchesComplete => {
                let build_arches = resolve_build_arches(&settings);

                if build_arches.len() == 1 {
                    // Single architecture -- no manifest assembly needed.
                    // The image was pushed directly to the canonical tag.
                    let oci_repo = &config.oci_repository;
                    let new_image = format!("{oci_repo}:{short_sha}");

                    // Verify the image is pullable before patching the deployment
                    // to avoid ImagePullBackOff errors.
                    if !verify_image_available(http, state, &new_image).await {
                        tracing::info!(
                            deployment = %dep_name,
                            image = %new_image,
                            "deferring deployment update until image is available"
                        );
                        continue;
                    }

                    tracing::info!(
                        deployment = %dep_name,
                        image = %new_image,
                        "single-arch build succeeded, updating deployment image"
                    );

                    let dep_api = state.deployments_api(ns)?;
                    let image_patch = serde_json::json!({
                        "spec": {
                            "template": {
                                "spec": {
                                    "containers": [{
                                        "name": dep_name,
                                        "image": new_image,
                                    }]
                                }
                            }
                        }
                    });
                    let _ = dep_api
                        .patch(
                            dep_name,
                            &PatchParams::default(),
                            &Patch::Strategic(image_patch),
                        )
                        .await;

                    // Ensure the deckwatch application label is present on the
                    // deployment metadata (it can get stripped by other controllers).
                    let label_patch = serde_json::json!({
                        "metadata": {
                            "labels": {
                                "deckwatch.io/application": dep_name
                            }
                        }
                    });
                    let _ = dep_api
                        .patch(
                            dep_name,
                            &PatchParams::default(),
                            &Patch::Strategic(label_patch),
                        )
                        .await;

                    sync_cronjob_images(&state.kube_client, ns, &new_image).await;

                    update_gitops_config_field(&state.db, &config.application_id, |active| {
                        active.last_build_status = Set(Some("success".to_string()));
                        active.last_build_time = Set(Some(now));
                        active.last_build_error = Set(None);
                        active.updated_at = Set(now);
                    })
                    .await?;
                    metrics::record_gitops_build(ns, dep_name, "success");

                    let build_log = capture_build_group_logs(state, ns, build_group).await;
                    update_build_status(&state.db, build_group, "succeeded", None, build_log).await;

                    cleanup_build_group_jobs(&jobs_api, build_group).await;
                } else {
                    // Multi-arch: create the manifest assembly job.
                    tracing::info!(
                        deployment = %dep_name,
                        build_group = %build_group,
                        "all arch builds complete, creating manifest assembly job"
                    );
                    if let Err(e) =
                        create_manifest_job(state, ns, dep_name, build_group, short_sha, &settings)
                            .await
                    {
                        tracing::error!(
                            deployment = %dep_name,
                            error = %e,
                            "failed to create manifest assembly job"
                        );
                        update_gitops_config_field(&state.db, &config.application_id, |active| {
                            active.last_build_status = Set(Some("failed".to_string()));
                            active.last_build_error =
                                Set(Some(format!("failed to create manifest assembly job: {e}")));
                            active.last_build_time = Set(Some(now));
                            active.updated_at = Set(now);
                        })
                        .await?;
                        metrics::record_gitops_build(ns, dep_name, "failure");

                        let build_log = capture_build_group_logs(state, ns, build_group).await;
                        update_build_status(
                            &state.db,
                            build_group,
                            "failed",
                            Some("failed to create manifest assembly job"),
                            build_log,
                        )
                        .await;

                        cleanup_build_group_jobs(&jobs_api, build_group).await;
                    }
                }
            }
            BuildGroupStatus::ManifestComplete => {
                // The full multi-arch build is done. Update the deployment.
                let oci_repo = &config.oci_repository;
                let new_image = format!("{oci_repo}:{short_sha}");

                // Verify the image is pullable before patching the deployment
                // to avoid ImagePullBackOff errors.
                if !verify_image_available(http, state, &new_image).await {
                    tracing::info!(
                        deployment = %dep_name,
                        image = %new_image,
                        "deferring deployment update until image is available"
                    );
                    continue;
                }

                tracing::info!(
                    deployment = %dep_name,
                    image = %new_image,
                    "multi-arch build succeeded, updating deployment image"
                );

                let dep_api = state.deployments_api(ns)?;
                let image_patch = serde_json::json!({
                    "spec": {
                        "template": {
                            "spec": {
                                "containers": [{
                                    "name": dep_name,
                                    "image": new_image,
                                }]
                            }
                        }
                    }
                });
                let _ = dep_api
                    .patch(
                        dep_name,
                        &PatchParams::default(),
                        &Patch::Strategic(image_patch),
                    )
                    .await;

                // Ensure the deckwatch application label is present on the
                // deployment metadata (it can get stripped by other controllers).
                let label_patch = serde_json::json!({
                    "metadata": {
                        "labels": {
                            "deckwatch.io/application": dep_name
                        }
                    }
                });
                let _ = dep_api
                    .patch(
                        dep_name,
                        &PatchParams::default(),
                        &Patch::Strategic(label_patch),
                    )
                    .await;

                sync_cronjob_images(&state.kube_client, ns, &new_image).await;

                update_gitops_config_field(&state.db, &config.application_id, |active| {
                    active.last_build_status = Set(Some("success".to_string()));
                    active.last_build_time = Set(Some(now));
                    active.last_build_error = Set(None);
                    active.updated_at = Set(now);
                })
                .await?;
                metrics::record_gitops_build(ns, dep_name, "success");

                let build_log = capture_build_group_logs(state, ns, build_group).await;
                update_build_status(&state.db, build_group, "succeeded", None, build_log).await;

                cleanup_build_group_jobs(&jobs_api, build_group).await;
            }
            BuildGroupStatus::Failed(reason) => {
                tracing::warn!(
                    deployment = %dep_name,
                    reason = %reason,
                    "multi-arch build failed"
                );

                update_gitops_config_field(&state.db, &config.application_id, |active| {
                    active.last_build_status = Set(Some("failed".to_string()));
                    active.last_build_error = Set(Some(reason.clone()));
                    active.last_build_time = Set(Some(now));
                    active.updated_at = Set(now);
                })
                .await?;
                metrics::record_gitops_build(ns, dep_name, "failure");

                let build_log = capture_build_group_logs(state, ns, build_group).await;
                update_build_status(&state.db, build_group, "failed", Some(&reason), build_log)
                    .await;

                cleanup_build_group_jobs(&jobs_api, build_group).await;
            }
        }
    }

    Ok(())
}

/// Load the gitops_configs row for the given application_id, apply the
/// provided mutations to the active model, and save it back. Returns an
/// error if the row is not found.
async fn update_gitops_config_field<F>(
    db: &sea_orm::DatabaseConnection,
    application_id: &str,
    mutate: F,
) -> anyhow::Result<()>
where
    F: FnOnce(&mut gitops_configs::ActiveModel),
{
    use sea_orm::QueryFilter;

    let row = gitops_configs::Entity::find()
        .filter(gitops_configs::Column::ApplicationId.eq(application_id))
        .one(db)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no gitops config found for {application_id}"))?;

    let mut active: gitops_configs::ActiveModel = row.into();
    mutate(&mut active);
    active.update(db).await?;

    Ok(())
}

/// Maximum number of bytes to store for a build log. Logs larger than this
/// are truncated to the last `MAX_BUILD_LOG_BYTES` bytes so the most recent
/// (and usually most relevant) output is preserved.
const MAX_BUILD_LOG_BYTES: usize = 64 * 1024;

/// `logs` cut to its last [`MAX_BUILD_LOG_BYTES`] bytes when longer, starting
/// at the next line and after a note saying so. The end of a build log is
/// usually the most informative part (errors, the final steps). The cut moves
/// forward to a character boundary: build output is arbitrary text, and a
/// multi-byte character at the cut must not panic.
fn keep_log_tail(logs: String) -> String {
    if logs.len() <= MAX_BUILD_LOG_BYTES {
        return logs;
    }
    let mut cut = logs.len() - MAX_BUILD_LOG_BYTES;
    while !logs.is_char_boundary(cut) {
        cut += 1;
    }
    let tail = &logs[cut..];
    // Find the first newline so we don't start mid-line.
    let start = tail.find('\n').map(|i| i + 1).unwrap_or(0);
    format!(
        "[truncated — showing last ~{}KB]\n{}",
        MAX_BUILD_LOG_BYTES / 1024,
        &tail[start..]
    )
}

/// The first 7 characters of a commit SHA, for job names, image tags and
/// messages. A stored SHA can come from places other than a git server (a
/// webhook payload, an imported annotation), so it is cut by characters, not
/// bytes.
fn abbreviate_sha(sha: &str) -> &str {
    let end = sha.char_indices().nth(7).map_or(sha.len(), |(i, _)| i);
    &sha[..end]
}

/// Capture build pod logs for the given job. Returns `None` (with a warning)
/// if the pod or its logs cannot be retrieved — log capture must never block
/// the cleanup path.
async fn capture_build_log(state: &AppState, ns: &str, job_name: &str) -> Option<String> {
    let pods_api = match state.pods_api(ns) {
        Ok(api) => api,
        Err(e) => {
            tracing::warn!(error = %e, job_name, "failed to get pods API for build log capture");
            return None;
        }
    };

    let lp = ListParams::default().labels(&format!("job-name={job_name}"));
    let pod_list = match pods_api.list(&lp).await {
        Ok(list) => list,
        Err(e) => {
            tracing::warn!(error = %e, job_name, "failed to list pods for build log capture");
            return None;
        }
    };

    let pod_name = pod_list
        .items
        .first()
        .and_then(|p| p.metadata.name.as_deref())?;

    let log_params = LogParams {
        timestamps: true,
        ..Default::default()
    };

    match pods_api.logs(pod_name, &log_params).await {
        Ok(logs) => Some(keep_log_tail(logs)),
        Err(e) => {
            tracing::warn!(error = %e, job_name, pod_name, "failed to fetch build pod logs");
            None
        }
    }
}

/// Update a build row in the database by job name. Fire-and-forget — logs a
/// warning on failure so the watcher loop is not interrupted.
async fn update_build_status(
    db: &sea_orm::DatabaseConnection,
    job_name: &str,
    status: &str,
    error_message: Option<&str>,
    build_log: Option<String>,
) {
    use sea_orm::QueryFilter;

    let row = match builds::Entity::find()
        .filter(builds::Column::JobName.eq(job_name))
        .one(db)
        .await
    {
        Ok(Some(r)) => r,
        Ok(None) => {
            tracing::debug!(job_name, "no builds DB row found for job; skipping update");
            return;
        }
        Err(e) => {
            tracing::warn!(error = %e, job_name, "failed to query builds table");
            return;
        }
    };

    let now_utc = now_utc();

    // Capture started_at and application_id before consuming `row` into the
    // ActiveModel so we can record build duration.
    let application_id = row.application_id.clone();
    let started_at = row.started_at;
    if let Some(started) = started_at {
        let duration_s = (now_utc - started).num_milliseconds().max(0) as f64 / 1000.0;
        let (ns, dep_name) = application_id
            .split_once("/")
            .unwrap_or(("unknown", "unknown"));
        metrics::record_build_duration(ns, dep_name, status, duration_s);
    }

    let mut active: builds::ActiveModel = row.into();
    active.status = Set(status.to_string());
    active.completed_at = Set(Some(now_utc));
    active.error_message = Set(error_message.map(|s| s.to_string()));
    active.build_log = Set(build_log);

    if let Err(e) = active.update(db).await {
        tracing::warn!(error = %e, job_name, "failed to update build row in database");
    }
}

/// Hash a JSON patch value to a `u64` fingerprint using the standard library's
/// `DefaultHasher`. No external dependencies required. The hash is computed from
/// the compact JSON string so it captures every field and value.
pub(crate) fn fingerprint_patch(patch: &serde_json::Value) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    let s = patch.to_string();
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// Build a JSON container object for a sidecar spec. Used when assembling the
/// SSA patch for deployments and cronjobs.
fn sidecar_to_json(s: &SidecarSpec) -> serde_json::Value {
    let mut c = serde_json::json!({
        "name": s.name,
        "image": s.image,
    });
    if let Some(port) = s.port {
        c["ports"] = serde_json::json!([{"containerPort": port}]);
    }
    if !s.env.is_empty() {
        c["env"] = serde_json::json!(s
            .env
            .iter()
            .map(|e| serde_json::json!({
                "name": e.name,
                "value": e.value,
            }))
            .collect::<Vec<_>>());
    }
    if !s.volume_mounts.is_empty() {
        c["volumeMounts"] = serde_json::json!(s
            .volume_mounts
            .iter()
            .map(|vm| {
                let mut obj = serde_json::json!({
                    "name": vm.name,
                    "mountPath": vm.mount_path,
                });
                if vm.read_only {
                    obj["readOnly"] = serde_json::json!(true);
                }
                if let Some(ref sp) = vm.sub_path {
                    obj["subPath"] = serde_json::json!(sp);
                }
                obj
            })
            .collect::<Vec<_>>());
    }
    // Prefer split request/limit fields; fall back to deprecated cpu/memory.
    let cpu_req = s.cpu_request.as_deref().or(s.cpu.as_deref());
    let cpu_lim = s.cpu_limit.as_deref().or(s.cpu.as_deref());
    let mem_req = s.memory_request.as_deref().or(s.memory.as_deref());
    let mem_lim = s.memory_limit.as_deref().or(s.memory.as_deref());
    if cpu_req.is_some() || cpu_lim.is_some() || mem_req.is_some() || mem_lim.is_some() {
        let mut req = serde_json::Map::new();
        let mut lim = serde_json::Map::new();
        if let Some(c) = cpu_req {
            req.insert("cpu".to_string(), serde_json::json!(c));
        }
        if let Some(c) = cpu_lim {
            lim.insert("cpu".to_string(), serde_json::json!(c));
        }
        if let Some(m) = mem_req {
            req.insert("memory".to_string(), serde_json::json!(m));
        }
        if let Some(m) = mem_lim {
            lim.insert("memory".to_string(), serde_json::json!(m));
        }
        c["resources"] = serde_json::json!({
            "requests": req,
            "limits": lim,
        });
    }
    c
}

/// Build a Kubernetes volume JSON object from a VolumeSpec.
fn volume_spec_to_json(v: &VolumeSpec) -> serde_json::Value {
    match v.volume_type.as_str() {
        "emptyDir" => {
            let mut ed = serde_json::Map::new();
            if let Some(ref limit) = v.size_limit {
                ed.insert("sizeLimit".to_string(), serde_json::json!(limit));
            }
            serde_json::json!({"name": v.name, "emptyDir": ed})
        }
        "secret" => serde_json::json!({
            "name": v.name,
            "secret": {"secretName": v.source_name},
        }),
        "configMap" => serde_json::json!({
            "name": v.name,
            "configMap": {"name": v.source_name},
        }),
        _ => serde_json::json!({"name": v.name}),
    }
}

/// Server-side apply field manager for everything
/// `reconcile_application_plugins` writes to an application's deployments
/// and cronjobs: resource annotations and labels, env vars, sidecars, init
/// containers and their volumes. Releasing those fields has to use the same
/// manager.
const PLUGIN_RESOURCES_FIELD_MANAGER: &str = "deckwatch-plugin-resources";

/// Label that makes a deployment or cronjob a member of an application.
const APP_LABEL: &str = "deckwatch.io/application";

/// Annotation `reconcile_application_plugins` applies, with the plugin
/// resource fields, to every workload it patches: the id of the database
/// whose provisioned resources the fields came from ([`plugin_fields_owner`]).
///
/// It is the sweep's positive evidence. A database that has no rows for an
/// application can't tell a removed resource from one it never knew about
/// (it may be new, reset, restored, or another deckwatch's), so the sweep
/// releases fields only from workloads this database's reconciler patched.
/// Not under `deckwatch.io/`, whose annotations GitOps clean-up removes.
pub(crate) const PLUGIN_FIELDS_OWNER_ANNOTATION: &str = "plugins.deckwatch.io/fields-owner";

/// Settings-table key of this database's [`PLUGIN_FIELDS_OWNER_ANNOTATION`]
/// value.
const PLUGIN_FIELDS_OWNER_KEY: &str = "plugin_fields_owner";

/// This database's plugin fields owner id ([`PLUGIN_FIELDS_OWNER_ANNOTATION`]):
/// a random id, created the first time it's needed and kept in the settings
/// table.
pub(crate) async fn plugin_fields_owner(
    db: &sea_orm::DatabaseConnection,
) -> Result<String, sea_orm::DbErr> {
    use crate::entities::settings;
    if let Some(row) = settings::Entity::find_by_id(PLUGIN_FIELDS_OWNER_KEY)
        .one(db)
        .await?
    {
        return Ok(row.value);
    }
    let row = settings::ActiveModel {
        key: Set(PLUGIN_FIELDS_OWNER_KEY.to_string()),
        value: Set(uuid::Uuid::new_v4().to_string()),
        updated_at: Set(now_utc()),
    };
    // Another replica sharing the database may create it at the same time;
    // whichever row landed is the id.
    let _ = settings::Entity::insert(row)
        .on_conflict(
            sea_orm::sea_query::OnConflict::column(settings::Column::Key)
                .do_nothing()
                .to_owned(),
        )
        .exec(db)
        .await;
    settings::Entity::find_by_id(PLUGIN_FIELDS_OWNER_KEY)
        .one(db)
        .await?
        .map(|row| row.value)
        .ok_or_else(|| sea_orm::DbErr::RecordNotFound(PLUGIN_FIELDS_OWNER_KEY.to_string()))
}

fn plugin_resources_patch_params() -> PatchParams {
    PatchParams::apply(PLUGIN_RESOURCES_FIELD_MANAGER).force()
}

/// Key into `AppState::plugin_patch_fingerprints` for a deployment.
fn deployment_fingerprint_key(ns: &str, name: &str) -> String {
    format!("{ns}/{name}")
}

/// Key into `AppState::plugin_patch_fingerprints` for a cronjob.
fn cronjob_fingerprint_key(ns: &str, name: &str) -> String {
    format!("cj:{ns}/{name}")
}

/// The object to server-side apply to give up every field
/// [`PLUGIN_RESOURCES_FIELD_MANAGER`] owns on a workload.
///
/// It carries nothing but identity fields, which the API server doesn't
/// track as owned. Every field the manager owned is therefore missing from
/// the new apply, so the API server removes the ones no other manager owns
/// (a field another manager also owns stays) and drops the manager's
/// `managedFields` entry.
fn release_patch(api_version: &str, kind: &str, ns: &str, name: &str) -> serde_json::Value {
    serde_json::json!({
        "apiVersion": api_version,
        "kind": kind,
        "metadata": {
            "name": name,
            "namespace": ns,
        },
    })
}

/// Whether [`PLUGIN_RESOURCES_FIELD_MANAGER`] has applied fields to this
/// object that it hasn't released.
fn owns_plugin_resource_fields(meta: &ObjectMeta) -> bool {
    meta.managed_fields.iter().flatten().any(|entry| {
        entry.manager.as_deref() == Some(PLUGIN_RESOURCES_FIELD_MANAGER)
            && entry.operation.as_deref() == Some("Apply")
    })
}

/// What the sweep knows about where a workload's plugin resource fields came
/// from.
pub(crate) struct Provenance<'a> {
    /// This database's [`PLUGIN_FIELDS_OWNER_ANNOTATION`] value.
    pub owner: &'a str,
    /// Every application in this database's `applications` table.
    pub known_apps: &'a BTreeSet<String>,
}

/// The namespace and name of a workload whose plugin resource fields should
/// be released: the field manager still owns fields on it, but the workload
/// no longer belongs to an application with provisioned resources. Either
/// the application's last resource was removed, or the workload lost its
/// application label (removed from the application, or the application was
/// deleted, which also deletes its resources).
///
/// Only with positive evidence that this database applied the fields: the
/// workload carries this database's [`PLUGIN_FIELDS_OWNER_ANNOTATION`].
/// Fields applied before the annotation existed carry none; they're released
/// only for an application this database knows. Fields another database
/// applied, or that a fresh or reset database never saw, are never touched.
fn stale_plugin_workload<'a>(
    meta: &'a ObjectMeta,
    apps_with_resources: &BTreeSet<String>,
    provenance: &Provenance<'_>,
) -> Option<(&'a str, &'a str)> {
    let ns = meta.namespace.as_deref()?;
    let name = meta.name.as_deref()?;
    if !owns_plugin_resource_fields(meta) {
        return None;
    }
    let app = meta
        .labels
        .as_ref()
        .and_then(|labels| labels.get(APP_LABEL))
        .map(|app| format!("{ns}/{app}"));
    if app
        .as_ref()
        .is_some_and(|app| apps_with_resources.contains(app))
    {
        return None;
    }
    let owner = meta
        .annotations
        .as_ref()
        .and_then(|annotations| annotations.get(PLUGIN_FIELDS_OWNER_ANNOTATION));
    let applied_here = match owner {
        Some(owner) => owner == provenance.owner,
        None => app
            .as_ref()
            .is_some_and(|app| provenance.known_apps.contains(app)),
    };
    applied_here.then_some((ns, name))
}

/// Cross-cycle state for releasing the fields `reconcile_application_plugins`
/// applied to workloads whose application has no provisioned resources left.
///
/// The reconciler only patches workloads of applications that still have
/// resources, so nothing re-applies once an application's last resource is
/// gone: the fields have to be released explicitly. Finding those workloads
/// takes a LIST of every deployment and cronjob, so the reconciler only
/// sweeps when something could have gone stale (see [`Self::needed`]).
#[derive(Debug, Default)]
pub(crate) struct PluginFieldSweep {
    /// Applications that had provisioned resources in the previous cycle;
    /// `None` until the first cycle.
    apps_with_resources: Option<BTreeSet<String>>,
    /// The previous sweep hit an API error, so sweep again.
    retry: bool,
    /// Which plugins provisioned resources for each application in the
    /// previous cycle, so a release can be reported against them.
    plugins_by_app: BTreeMap<String, BTreeSet<String>>,
    /// This database's [`plugin_fields_owner`] id, once read.
    owner: Option<String>,
}

impl PluginFieldSweep {
    /// Sweep on the first cycle after startup (catches removals that
    /// happened while deckwatch was down, and fields older versions left on
    /// workloads of applications this database knows), whenever an
    /// application has lost all of its resources since the previous cycle,
    /// and after a sweep that failed part-way.
    fn needed(&self, apps_with_resources: &BTreeSet<String>) -> bool {
        self.retry
            || self
                .apps_with_resources
                .as_ref()
                .is_none_or(|previous| !previous.is_subset(apps_with_resources))
    }
}

/// Release everything [`PLUGIN_RESOURCES_FIELD_MANAGER`] still owns on
/// deployments and cronjobs that no longer belong to an application with
/// provisioned resources (see [`stale_plugin_workload`]).
///
/// The decision is made from the API server's `managedFields`, never from
/// the patch fingerprint cache: a cached "unchanged" fingerprint says
/// nothing about whether the fields are still there. After a release the
/// workload's fingerprint is dropped, so if the application provisions
/// resources again the first patch is sent even if it is byte-for-byte the
/// one sent before.
///
/// Returns `false` if any list or patch failed, so the caller sweeps again
/// next cycle.
async fn release_stale_plugin_fields(
    state: &AppState,
    apps_with_resources: &BTreeSet<String>,
    plugins_by_app: &BTreeMap<String, BTreeSet<String>>,
    owner: &str,
) -> bool {
    let known_apps: BTreeSet<String> = match crate::entities::applications::Entity::find()
        .all(&state.db)
        .await
    {
        Ok(apps) => apps.into_iter().map(|app| app.id).collect(),
        Err(e) => {
            tracing::warn!(error = %e, "reconcile_application_plugins: failed to list applications");
            return false;
        }
    };
    let provenance = Provenance {
        owner,
        known_apps: &known_apps,
    };
    let scopes: Vec<Option<&str>> = if state.allowed_namespaces.is_empty() {
        vec![None]
    } else {
        state
            .allowed_namespaces
            .iter()
            .map(|ns| Some(ns.as_str()))
            .collect()
    };

    let mut released_all = true;
    for scope in scopes {
        released_all &= release_stale_workloads::<Deployment>(
            state,
            scope,
            apps_with_resources,
            &provenance,
            plugins_by_app,
            deployment_fingerprint_key,
        )
        .await;
        released_all &= release_stale_workloads::<CronJob>(
            state,
            scope,
            apps_with_resources,
            &provenance,
            plugins_by_app,
            cronjob_fingerprint_key,
        )
        .await;
    }
    released_all
}

/// [`release_stale_plugin_fields`] for one workload kind in one namespace
/// (or in every namespace, when `scope` is `None`).
async fn release_stale_workloads<K>(
    state: &AppState,
    scope: Option<&str>,
    apps_with_resources: &BTreeSet<String>,
    provenance: &Provenance<'_>,
    plugins_by_app: &BTreeMap<String, BTreeSet<String>>,
    fingerprint_key: fn(&str, &str) -> String,
) -> bool
where
    K: kube::Resource<Scope = k8s_openapi::NamespaceResourceScope, DynamicType = ()>
        + Clone
        + serde::de::DeserializeOwned
        + std::fmt::Debug,
{
    let kind = K::kind(&());
    let api_version = K::api_version(&());

    let list_api: Api<K> = match scope {
        Some(ns) => Api::namespaced(state.kube_client.clone(), ns),
        None => Api::all(state.kube_client.clone()),
    };
    let workloads = match list_api.list_metadata(&ListParams::default()).await {
        Ok(list) => list.items,
        Err(e) => {
            tracing::warn!(
                kind = %kind,
                namespace = scope.unwrap_or("*"),
                error = %e,
                "reconcile_application_plugins: failed to list workloads to release plugin resource fields"
            );
            return false;
        }
    };

    let mut released_all = true;
    for workload in &workloads {
        let Some((ns, name)) =
            stale_plugin_workload(&workload.metadata, apps_with_resources, provenance)
        else {
            continue;
        };
        let api: Api<K> = Api::namespaced(state.kube_client.clone(), ns);
        let patch = release_patch(&api_version, &kind, ns, name);
        match api
            .patch(
                name,
                &plugin_resources_patch_params(),
                &Patch::Apply(&patch),
            )
            .await
        {
            Ok(_) => {
                state
                    .plugin_patch_fingerprints
                    .lock()
                    .await
                    .remove(&fingerprint_key(ns, name));
                tracing::info!(
                    kind = %kind,
                    namespace = %ns,
                    name = %name,
                    "reconcile_application_plugins: released plugin resource fields (no provisioned resources left)"
                );
                report_fields_released(
                    state,
                    &workload.metadata,
                    &api_version,
                    &kind,
                    plugins_by_app,
                );
            }
            Err(e) => {
                tracing::warn!(
                    kind = %kind,
                    namespace = %ns,
                    name = %name,
                    error = %e,
                    "reconcile_application_plugins: failed to release plugin resource fields"
                );
                released_all = false;
            }
        }
    }
    released_all
}

/// Report a release as an `info` event (`plugin.fields_released`) for each
/// plugin that had provisioned resources in the workload's application last
/// cycle. A workload that lost its application label, or a release on the
/// first cycle after startup, can't be attributed and is reported under
/// `deckwatch`.
fn report_fields_released(
    state: &AppState,
    meta: &ObjectMeta,
    api_version: &str,
    kind: &str,
    plugins_by_app: &BTreeMap<String, BTreeSet<String>>,
) {
    let (Some(ns), Some(name)) = (meta.namespace.as_deref(), meta.name.as_deref()) else {
        return;
    };
    let app = meta
        .labels
        .as_ref()
        .and_then(|labels| labels.get(APP_LABEL))
        .map(|app| format!("{ns}/{app}"));
    let plugins: Vec<&str> = app
        .as_ref()
        .and_then(|app| plugins_by_app.get(app))
        .map(|plugins| plugins.iter().map(String::as_str).collect())
        .filter(|plugins: &Vec<&str>| !plugins.is_empty())
        .unwrap_or_else(|| vec!["deckwatch"]);
    let mut event = crate::plugin_events::host_event(
        crate::plugins::EventSeverity::Info,
        crate::plugin_events::codes::FIELDS_RELEASED,
        format!(
            "released the env vars, sidecars and annotations that provisioned resources added \
             to {kind} {ns}/{name}: its application has no provisioned resources left"
        ),
        &crate::plugin_events::SecretScrubber::default(),
    );
    event.object = Some(crate::plugins::KubernetesObjectRef {
        api_version: api_version.to_string(),
        kind: kind.to_string(),
        name: name.to_string(),
    });
    for plugin in plugins {
        state
            .plugin_telemetry
            .log_events(plugin, "provision", std::slice::from_ref(&event));
    }
    state
        .plugin_telemetry
        .kube_event(crate::plugin_k8s_events::KubeEventRequest {
            application_id: app.unwrap_or_default(),
            targets: vec![crate::plugin_k8s_events::WorkloadRef {
                api_version: api_version.to_string(),
                kind: kind.to_string(),
                namespace: ns.to_string(),
                name: name.to_string(),
                uid: meta.uid.clone(),
            }],
            event: crate::plugin_k8s_events::KubeEvent {
                warning: false,
                reason: crate::plugin_k8s_events::reasons::FIELDS_RELEASED,
                action: "ReleaseFields".to_string(),
                note: crate::plugin_k8s_events::note(&event.message),
            },
        });
}

pub(crate) async fn reconcile_application_plugins(state: &AppState, sweep: &mut PluginFieldSweep) {
    // Snapshot the fingerprint cache once for this reconcile cycle.
    // Each key is `"namespace/name"` and the value is the hash of the last
    // patch JSON we sent to the API server for that workload.
    let fingerprints_arc = state.plugin_patch_fingerprints.clone();

    let rows = match application_plugin_resources::Entity::find()
        .all(&state.db)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "reconcile_application_plugins: failed to query db");
            return;
        }
    };

    let owner = match &sweep.owner {
        Some(owner) => owner.clone(),
        None => match plugin_fields_owner(&state.db).await {
            Ok(owner) => sweep.owner.insert(owner).clone(),
            Err(e) => {
                tracing::warn!(error = %e, "reconcile_application_plugins: failed to read the plugin fields owner id");
                return;
            }
        },
    };

    // The loop below only patches applications that still have resources,
    // so it can drop the fields of a removed resource only while others
    // remain. Release what's left on workloads whose application has none.
    let apps_with_resources: BTreeSet<String> =
        rows.iter().map(|row| row.application_id.clone()).collect();
    if sweep.needed(&apps_with_resources) {
        sweep.retry = !release_stale_plugin_fields(
            state,
            &apps_with_resources,
            &sweep.plugins_by_app,
            &owner,
        )
        .await;
    }
    sweep.apps_with_resources = Some(apps_with_resources);
    sweep.plugins_by_app.clear();
    for row in &rows {
        sweep
            .plugins_by_app
            .entry(row.application_id.clone())
            .or_default()
            .insert(row.plugin_name.clone());
    }

    if rows.is_empty() {
        return;
    }

    // Snapshot the plugin list once.
    let plugins = {
        let guard = state.plugins.read().await;
        guard.clone()
    };

    let mut app_state: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut app_annotations: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut app_sidecars: HashMap<String, Vec<SidecarSpec>> = HashMap::new();
    // Provisioned resources keyed by app_id → "{plugin_name}/{resource_id}" → state map.
    let mut app_provisioned: HashMap<String, HashMap<String, HashMap<String, String>>> =
        HashMap::new();
    let mut app_init_containers: HashMap<String, Vec<SidecarSpec>> = HashMap::new();
    for row in rows {
        let state_map: HashMap<String, String> =
            serde_json::from_str(&row.state).unwrap_or_default();
        let ann_map: HashMap<String, String> =
            serde_json::from_str(&row.annotations).unwrap_or_default();
        let sidecars_raw: Vec<SidecarSpec> =
            serde_json::from_str(&row.sidecars).unwrap_or_default();

        // Build the provisioned_resources key used by PluginContext.
        let resource_key = format!("{}/{}", row.plugin_name, row.resource_id);
        app_provisioned
            .entry(row.application_id.clone())
            .or_default()
            .insert(resource_key, state_map.clone());

        let init_containers_raw: Vec<SidecarSpec> =
            serde_json::from_str(&row.init_containers).unwrap_or_default();
        let state_entry = app_state.entry(row.application_id.clone()).or_default();
        state_entry.extend(state_map);
        if !ann_map.is_empty() {
            let ann_entry = app_annotations
                .entry(row.application_id.clone())
                .or_default();
            ann_entry.extend(ann_map);
        }
        if !sidecars_raw.is_empty() {
            let sidecar_entry = app_sidecars.entry(row.application_id.clone()).or_default();
            sidecar_entry.extend(sidecars_raw);
        }
        if !init_containers_raw.is_empty() {
            let ic_entry = app_init_containers.entry(row.application_id).or_default();
            ic_entry.extend(init_containers_raw);
        }
    }

    // Every application with rows is patched, even when they add no env,
    // sidecars or init containers: the apply is what drops the fields of a
    // removed resource (and applies annotation-only resources).
    for (app_id, env_map) in &app_state {
        let sidecars = app_sidecars.get(app_id).cloned().unwrap_or_default();
        let init_containers = app_init_containers.get(app_id).cloned().unwrap_or_default();

        let (ns, app_name) = match app_id.split_once('/') {
            Some(pair) => pair,
            None => continue,
        };

        if !state.is_namespace_allowed(ns) {
            continue;
        }

        let reconcile_start = Instant::now();
        // One status update per plugin for this application's `apply` row,
        // covering every Deployment reconciled this cycle.
        let mut apply_status = crate::plugin_status::ApplyAggregate::default();

        let mut env_vars: Vec<EnvVar> = env_map
            .iter()
            .map(|(k, v)| EnvVar {
                name: k.clone(),
                value: Some(v.clone()),
                ..Default::default()
            })
            .collect();
        env_vars.sort_by(|a, b| a.name.cmp(&b.name));

        // Pre-compute volumes and primary_volume_mounts from all sidecars.
        let all_volumes: Vec<serde_json::Value> = {
            let mut seen = std::collections::HashSet::new();
            sidecars
                .iter()
                .flat_map(|s| &s.volumes)
                .filter(|v| seen.insert(v.name.clone()))
                .map(volume_spec_to_json)
                .collect()
        };
        let primary_vm_patch: Vec<serde_json::Value> = {
            let mut seen = std::collections::HashSet::new();
            sidecars
                .iter()
                .flat_map(|s| &s.primary_volume_mounts)
                .filter(|vm| seen.insert((vm.name.clone(), vm.mount_path.clone())))
                .map(|vm| {
                    let mut obj = serde_json::json!({
                        "name": vm.name,
                        "mountPath": vm.mount_path,
                    });
                    if vm.read_only {
                        obj["readOnly"] = serde_json::json!(true);
                    }
                    if let Some(ref sp) = vm.sub_path {
                        obj["subPath"] = serde_json::json!(sp);
                    }
                    obj
                })
                .collect()
        };

        let label_selector = format!("{APP_LABEL}={app_name}");
        let pp = plugin_resources_patch_params();

        let dep_api: Api<Deployment> = Api::namespaced(state.kube_client.clone(), ns);
        let lp = ListParams::default().labels(&label_selector);
        match dep_api.list(&lp).await {
            Ok(deps) => {
                for dep in deps.items {
                    let dep_name = match dep.metadata.name.as_deref() {
                        Some(n) => n.to_string(),
                        None => continue,
                    };

                    // Start with DB-persisted annotations (from ResourceProvisionResult).
                    let mut final_annotations =
                        app_annotations.get(app_id).cloned().unwrap_or_default();
                    let mut final_labels: HashMap<String, String> = HashMap::new();

                    // Call each loaded plugin to collect deployment_annotations,
                    // deployment_labels, and warnings from PluginResult.
                    if !plugins.is_empty() {
                        let provisioned_resources =
                            app_provisioned.get(app_id).cloned().unwrap_or_default();
                        let ctx = crate::plugins::PluginContext {
                            namespace: ns.to_string(),
                            deployment_name: dep_name.clone(),
                            annotations: dep
                                .metadata
                                .annotations
                                .clone()
                                .unwrap_or_default()
                                .into_iter()
                                .collect(),
                            labels: dep
                                .spec
                                .as_ref()
                                .and_then(|s| s.template.metadata.as_ref())
                                .and_then(|m| m.labels.as_ref())
                                .cloned()
                                .unwrap_or_default()
                                .into_iter()
                                .collect(),
                            plugin_outputs: Default::default(),
                            provisioned_resources,
                            trace_context: None,
                        };

                        let call = crate::plugins::PluginCall::new(
                            &state.plugin_telemetry,
                            crate::plugins::Trigger::Reconcile,
                        )
                        .namespace(ns)
                        .application(app_name)
                        .deployment(&dep_name);
                        for plugin in crate::plugins::sort_by_dependencies(&plugins) {
                            // The funnel logs failures and warnings in the
                            // plugin's span.
                            let outcome = crate::plugins::run_plugin(plugin, &ctx, &call).await;
                            if let Some(result) = &outcome.result {
                                final_annotations.extend(result.deployment_annotations.clone());
                                final_labels.extend(result.deployment_labels.clone());
                            }
                            apply_status.add(
                                app_id,
                                &outcome.plugin,
                                crate::plugin_k8s_events::WorkloadRef::of_deployment(&dep),
                                outcome.health(),
                                outcome.reports(),
                                outcome.trace_id.clone(),
                            );
                        }
                    }

                    let primary_name = dep
                        .spec
                        .as_ref()
                        .and_then(|s| s.template.spec.as_ref())
                        .and_then(|ps| ps.containers.first())
                        .map(|c| c.name.clone())
                        .unwrap_or_default();

                    let mut primary_patch = serde_json::json!({
                        "name": primary_name,
                        "env": env_vars.iter().map(|e| serde_json::json!({
                            "name": e.name,
                            "value": e.value.as_deref().unwrap_or(""),
                        })).collect::<Vec<_>>(),
                    });
                    if !primary_vm_patch.is_empty() {
                        primary_patch["volumeMounts"] = serde_json::json!(primary_vm_patch);
                    }

                    let mut containers_patch = vec![primary_patch];
                    containers_patch.extend(sidecars.iter().map(sidecar_to_json));

                    final_annotations
                        .insert(PLUGIN_FIELDS_OWNER_ANNOTATION.to_string(), owner.clone());
                    let mut metadata_patch = serde_json::json!({
                        "name": dep_name,
                        "namespace": ns,
                        "annotations": final_annotations,
                    });
                    if !final_labels.is_empty() {
                        metadata_patch["labels"] = serde_json::json!(final_labels);
                    }

                    let mut pod_spec_patch = serde_json::json!({
                        "containers": containers_patch,
                    });
                    if !all_volumes.is_empty() {
                        pod_spec_patch["volumes"] = serde_json::json!(all_volumes);
                    }
                    if !init_containers.is_empty() {
                        pod_spec_patch["initContainers"] = serde_json::json!(init_containers
                            .iter()
                            .map(sidecar_to_json)
                            .collect::<Vec<_>>());
                    }

                    let patch = serde_json::json!({
                        "apiVersion": "apps/v1",
                        "kind": "Deployment",
                        "metadata": metadata_patch,
                        "spec": {
                            "template": {
                                "spec": pod_spec_patch,
                            }
                        }
                    });

                    let fp_key = deployment_fingerprint_key(ns, &dep_name);
                    let new_fp = fingerprint_patch(&patch);
                    let skip = {
                        let fps = fingerprints_arc.lock().await;
                        fps.get(&fp_key).copied() == Some(new_fp)
                    };
                    if skip {
                        tracing::debug!(
                            namespace = %ns,
                            deployment = %dep_name,
                            "reconcile_application_plugins: patch unchanged, skipping"
                        );
                    } else if let Err(e) =
                        dep_api.patch(&dep_name, &pp, &Patch::Apply(&patch)).await
                    {
                        tracing::warn!(
                            namespace = %ns,
                            deployment = %dep_name,
                            error = %e,
                            "reconcile_application_plugins: failed to patch deployment"
                        );
                    } else {
                        fingerprints_arc.lock().await.insert(fp_key, new_fp);
                    }
                }
            }
            Err(e) => {
                tracing::warn!(namespace = %ns, error = %e, "reconcile_application_plugins: failed to list deployments");
            }
        }

        let cj_api = match state.cronjobs_api(ns) {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!(namespace = %ns, error = %e, "reconcile_application_plugins: failed to get cronjobs api");
                continue;
            }
        };

        match cj_api.list(&lp).await {
            Ok(cjs) => {
                for cj in cjs.items {
                    let cj_name = match cj.metadata.name.as_deref() {
                        Some(n) => n.to_string(),
                        None => continue,
                    };

                    let container_name = cj
                        .spec
                        .as_ref()
                        .and_then(|s| s.job_template.spec.as_ref())
                        .and_then(|js| js.template.spec.as_ref())
                        .and_then(|ps| ps.containers.first())
                        .map(|c| c.name.clone())
                        .unwrap_or_default();

                    let mut cj_primary_patch = serde_json::json!({
                        "name": container_name,
                        "env": env_vars.iter().map(|e| serde_json::json!({
                            "name": e.name,
                            "value": e.value.as_deref().unwrap_or(""),
                        })).collect::<Vec<_>>(),
                    });
                    if !primary_vm_patch.is_empty() {
                        cj_primary_patch["volumeMounts"] = serde_json::json!(primary_vm_patch);
                    }

                    let mut cj_containers_patch = vec![cj_primary_patch];
                    cj_containers_patch.extend(sidecars.iter().map(sidecar_to_json));

                    let mut cj_pod_spec_patch = serde_json::json!({
                        "containers": cj_containers_patch,
                    });
                    if !all_volumes.is_empty() {
                        cj_pod_spec_patch["volumes"] = serde_json::json!(all_volumes);
                    }
                    if !init_containers.is_empty() {
                        cj_pod_spec_patch["initContainers"] = serde_json::json!(init_containers
                            .iter()
                            .map(sidecar_to_json)
                            .collect::<Vec<_>>());
                    }

                    let patch = serde_json::json!({
                        "apiVersion": "batch/v1",
                        "kind": "CronJob",
                        "metadata": {
                            "name": cj_name,
                            "namespace": ns,
                            "annotations": { PLUGIN_FIELDS_OWNER_ANNOTATION: owner },
                        },
                        "spec": {
                            "jobTemplate": {
                                "spec": {
                                    "template": {
                                        "spec": cj_pod_spec_patch,
                                    }
                                }
                            }
                        }
                    });

                    let cj_typed_api: Api<CronJob> = Api::namespaced(state.kube_client.clone(), ns);
                    let cj_fp_key = cronjob_fingerprint_key(ns, &cj_name);
                    let cj_new_fp = fingerprint_patch(&patch);
                    let cj_skip = {
                        let fps = fingerprints_arc.lock().await;
                        fps.get(&cj_fp_key).copied() == Some(cj_new_fp)
                    };
                    if cj_skip {
                        tracing::debug!(
                            namespace = %ns,
                            cronjob = %cj_name,
                            "reconcile_application_plugins: patch unchanged, skipping"
                        );
                    } else if let Err(e) = cj_typed_api
                        .patch(&cj_name, &pp, &Patch::Apply(&patch))
                        .await
                    {
                        tracing::warn!(
                            namespace = %ns,
                            cronjob = %cj_name,
                            error = %e,
                            "reconcile_application_plugins: failed to patch cronjob"
                        );
                    } else {
                        fingerprints_arc.lock().await.insert(cj_fp_key, cj_new_fp);
                    }
                }
            }
            Err(e) => {
                tracing::warn!(namespace = %ns, error = %e, "reconcile_application_plugins: failed to list cronjobs");
            }
        }

        for update in apply_status.into_updates() {
            state.plugin_telemetry.report(update);
        }

        metrics::record_plugin_reconcile_duration(
            app_name,
            ns,
            reconcile_start.elapsed().as_secs_f64(),
        );
    }
}

/// Pending status values for provisioned resources.
///
/// A resource is considered pending if any `*_STATUS` key in its state JSON
/// holds one of these values, or if it looks like a database resource
/// (contains `DB_ENGINE` or `DB_STATUS`) but has no `DB_HOST` yet.
const PENDING_STATUS_VALUES: &[&str] = &["provisioning", "creating", "modifying", "backing-up"];

/// Return `true` if the serialised state JSON indicates the resource is still
/// being provisioned (i.e. the watcher should keep polling).
fn is_pending(state_json: &str) -> bool {
    let state: HashMap<String, String> = match serde_json::from_str(state_json) {
        Ok(m) => m,
        Err(_) => return false,
    };

    // Any *_STATUS key whose value is a known in-progress string.
    for (key, value) in &state {
        if key.ends_with("_STATUS") && PENDING_STATUS_VALUES.contains(&value.as_str()) {
            return true;
        }
    }

    // Database resource with an empty or missing endpoint.
    if state.contains_key("DB_ENGINE") || state.contains_key("DB_STATUS") {
        let db_host = state.get("DB_HOST").map(String::as_str).unwrap_or("");
        if db_host.is_empty() {
            return true;
        }
    }

    false
}

/// Background reconciler for provisioned plugin resources that are still pending.
///
/// Iterates every row in `application_plugin_resources` whose state looks like
/// an in-progress provisioning (see [`is_pending`]). For each such row it
/// re-calls the plugin's `provision()` export; if the returned state has grown
/// or is no longer pending the DB row is updated so that the env-var reconciler
/// and the UI reflect the real infrastructure state.
///
/// Errors from individual `provision()` calls are logged at WARN and never
/// abort the loop — the row simply stays pending and is retried next cycle.
async fn reconcile_pending_resources(state: &AppState) {
    let rows = match application_plugin_resources::Entity::find()
        .all(&state.db)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "reconcile_pending_resources: failed to query db");
            return;
        }
    };

    let pending: Vec<_> = rows.into_iter().filter(|r| is_pending(&r.state)).collect();
    if pending.is_empty() {
        return;
    }

    // Snapshot the plugin list once so we hold the lock for the minimum time.
    let plugins = {
        let guard = state.plugins.read().await;
        guard.clone()
    };

    for row in pending {
        let plugin_name = row.plugin_name.clone();
        let resource_id = row.resource_id.clone();
        let current_state_json = row.state.clone();

        // Parse application_id as "{ns}/{name}".
        // Clone into owned strings so there is no live borrow on `row` when
        // we later call `row.into()` to construct the ActiveModel.
        let (ns, app_name) = match row.application_id.split_once('/') {
            Some((n, a)) => (n.to_string(), a.to_string()),
            None => continue,
        };

        // Check retry_after_secs stored in annotations from a prior provision() call.
        // If updated_at + retry_after_secs > now, skip re-polling this cycle.
        {
            let ann: HashMap<String, String> =
                serde_json::from_str(&row.annotations).unwrap_or_default();
            if let Some(retry_secs) = ann
                .get("deckwatch.io/retry-after-secs")
                .and_then(|s| s.parse::<u64>().ok())
            {
                let now_secs = now_utc().timestamp() as u64;
                let updated_secs = row.updated_at.timestamp() as u64;
                if updated_secs + retry_secs > now_secs {
                    tracing::debug!(
                        plugin = %plugin_name,
                        namespace = %ns,
                        application = %app_name,
                        resource_id = %resource_id,
                        retry_after_secs = retry_secs,
                        "reconcile_pending_resources: skipping re-poll (retry_after_secs not elapsed)"
                    );
                    continue;
                }
            }
        }

        // Skip if the plugin is not currently loaded.
        let plugin = match plugins.iter().find(|p| p.name == plugin_name) {
            Some(p) => p,
            None => {
                tracing::debug!(
                    plugin = %plugin_name,
                    namespace = %ns,
                    application = %app_name,
                    "reconcile_pending_resources: plugin not loaded, skipping"
                );
                continue;
            }
        };

        let fields: HashMap<String, String> = serde_json::from_str(&row.fields).unwrap_or_default();

        let req = crate::plugins::ResourceProvisionRequest {
            application_name: app_name.to_string(),
            namespace: ns.to_string(),
            resource_id: resource_id.clone(),
            fields,
            trace_context: None,
        };

        let call = crate::plugins::PluginCall::new(
            &state.plugin_telemetry,
            crate::plugins::Trigger::StatusPoll,
        )
        .namespace(&ns)
        .application(&app_name)
        .resource(&resource_id);
        let (result, outcome) = crate::plugins::run_provision(plugin, &req, &call)
            .await
            .take_result();
        let status_key = crate::plugin_status::StatusKey::resource(
            &format!("{ns}/{app_name}"),
            &plugin_name,
            &resource_id,
        );
        state
            .plugin_telemetry
            .report(outcome.status_update(status_key.clone()));
        let Some(result) = result else {
            tracing::warn!(
                namespace = %ns,
                application = %app_name,
                plugin = %plugin_name,
                resource_id = %resource_id,
                error = %outcome.failure_summary(),
                "reconcile_pending_resources: provision() failed, will retry next cycle"
            );
            continue;
        };

        let current_state: HashMap<String, String> =
            serde_json::from_str(&current_state_json).unwrap_or_default();
        let keys_before = current_state.len();
        let keys_after = result.state.len();

        let new_state_json =
            serde_json::to_string(&result.state).unwrap_or_else(|_| "{}".to_string());

        // Use typed ProvisioningStatus to decide whether to write to DB.
        // Available/Failed are always written; Pending falls back to the
        // heuristic key-growth check for backward compat with old plugins.
        let should_update = match result.status {
            crate::plugins::ProvisioningStatus::Available
            | crate::plugins::ProvisioningStatus::Failed => true,
            // Pending, and any status a newer SDK adds (the enum is
            // `#[non_exhaustive]`).
            _ => keys_after > keys_before || !is_pending(&new_state_json),
        };
        if !should_update {
            continue;
        }

        let db_host = result.state.get("DB_HOST").cloned().unwrap_or_default();

        // Merge plugin annotations with the existing DB annotations.
        // Also persist retry_after_secs so the next cycle can honour it.
        let mut merged_annotations: HashMap<String, String> =
            serde_json::from_str(&row.annotations).unwrap_or_default();
        merged_annotations.extend(result.deployment_annotations.clone());
        if let Some(retry_secs) = result.retry_after_secs {
            merged_annotations.insert(
                "deckwatch.io/retry-after-secs".to_string(),
                retry_secs.to_string(),
            );
        } else {
            merged_annotations.remove("deckwatch.io/retry-after-secs");
        }

        let new_annotations_json =
            serde_json::to_string(&merged_annotations).unwrap_or_else(|_| "{}".to_string());
        let new_sidecars_json =
            serde_json::to_string(&result.sidecars).unwrap_or_else(|_| "[]".to_string());
        let now = now_utc();

        let mut active: application_plugin_resources::ActiveModel = row.into();
        active.state = Set(new_state_json);
        active.annotations = Set(new_annotations_json);
        active.sidecars = Set(new_sidecars_json);
        active.updated_at = Set(now);

        if let Err(e) = active.update(&state.db).await {
            tracing::warn!(
                namespace = %ns,
                application = %app_name,
                plugin = %plugin_name,
                resource_id = %resource_id,
                error = %e,
                "reconcile_pending_resources: failed to update row"
            );
            continue;
        }

        // Resources often only become available on a background poll (e.g. an
        // RDS instance finishing creation), so plugins ask for their
        // ServiceAccounts and emit their Kubernetes objects (bootstrap Jobs)
        // here. Create and apply them the same way the provision/refresh
        // handlers do.
        {
            let failures = crate::plugins::apply_provision_objects(
                &outcome,
                &result,
                &ns,
                &state.kube_client,
                &state.plugin_telemetry,
            )
            .await;
            if !failures.is_empty() {
                state
                    .plugin_telemetry
                    .report(crate::plugin_status::StatusUpdate {
                        key: status_key,
                        export: "provision".to_string(),
                        trigger: "status_poll".to_string(),
                        health: crate::plugin_events::Health::Failing,
                        trace_id: outcome.trace_id.clone(),
                        events: failures,
                        merge: true,
                        ..Default::default()
                    });
            }
        }

        tracing::info!(
            namespace = %ns,
            application = %app_name,
            plugin = %plugin_name,
            resource_id = %resource_id,
            state_keys_before = keys_before,
            state_keys_after = keys_after,
            db_host = %db_host,
            status = ?result.status,
            "resource status updated"
        );
    }
}

/// Refresh all resource-count gauges. Runs once per poll cycle.
///
/// For deployments we break down by (namespace, status) so Prometheus can
/// alert on degraded/failed counts. For ingresses we break down by namespace.
/// The gitops watcher count is a simple scalar.
async fn update_resource_gauges(state: &AppState) {
    // ---- gitops watchers gauge ----
    match gitops_configs::Entity::find().count(&state.db).await {
        Ok(count) => metrics::set_gitops_watchers(count as f64),
        Err(e) => tracing::debug!(error = %e, "failed to count gitops configs"),
    }

    // Determine which namespaces to scan.
    let namespaces: Vec<String> = if state.allowed_namespaces.is_empty() {
        // All namespaces mode: list namespaces from the cluster.
        let ns_api = state.namespaces_api();
        match ns_api.list(&ListParams::default()).await {
            Ok(ns_list) => ns_list
                .iter()
                .filter_map(|ns| ns.metadata.name.clone())
                .collect(),
            Err(e) => {
                tracing::debug!(error = %e, "failed to list namespaces for gauge update");
                return;
            }
        }
    } else {
        state.allowed_namespaces.clone()
    };

    // Phase labels used for the deployment gauge. Order matches DeploymentPhase.
    let phase_labels = [
        "available",
        "progressing",
        "degraded",
        "failed",
        "scaled_to_zero",
    ];

    for ns in &namespaces {
        // ---- deployments gauge ----
        let dep_api: Api<Deployment> = Api::namespaced(state.kube_client.clone(), ns);
        match dep_api.list(&ListParams::default()).await {
            Ok(deps) => {
                let mut counts: HashMap<&str, f64> = HashMap::new();
                for label in &phase_labels {
                    counts.insert(label, 0.0);
                }
                for dep in deps.iter() {
                    let phase = deployment_phase(dep);
                    let label = match phase {
                        crate::kube_ext::DeploymentPhase::Available => "available",
                        crate::kube_ext::DeploymentPhase::Progressing => "progressing",
                        crate::kube_ext::DeploymentPhase::Degraded => "degraded",
                        crate::kube_ext::DeploymentPhase::Failed => "failed",
                        crate::kube_ext::DeploymentPhase::ScaledToZero => "scaled_to_zero",
                    };
                    *counts.entry(label).or_insert(0.0) += 1.0;
                }
                for (status, count) in &counts {
                    metrics::set_deployments_managed(ns, status, *count);
                }
            }
            Err(e) => {
                tracing::debug!(namespace = %ns, error = %e, "failed to list deployments for gauge");
            }
        }

        // ---- ingresses gauge ----
        let ing_api: Api<k8s_openapi::api::networking::v1::Ingress> =
            Api::namespaced(state.kube_client.clone(), ns);
        match ing_api.list(&ListParams::default()).await {
            Ok(ingresses) => {
                metrics::set_ingresses_managed(ns, ingresses.items.len() as f64);
            }
            Err(e) => {
                tracing::debug!(namespace = %ns, error = %e, "failed to list ingresses for gauge");
            }
        }
    }
}

#[cfg(test)]
#[path = "watcher_tests.rs"]
mod watcher_tests;
