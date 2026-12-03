//! Agent Skills over MCP (the Skills extension,
//! `io.modelcontextprotocol/skills`), served with mcp-k8s's skills engine
//! (`mcp_k8s::skills`) on protocol revision 2026-07-28.
//!
//! deckwatch serves:
//!
//! - **Built-in skills:** mcp-k8s's bundled `safe-rollout` (with
//!   [`LIBRARY_EDITS`]), and deckwatch's own from the repository's top-level
//!   `skills/` directory, embedded at build time ([`built_in`]).
//! - **Plugin skills:** the `skills` of each loaded plugin's `metadata()`
//!   (deckwatch-plugin-sdk 0.10.2), while the plugin is enabled and loaded.
//!   [`check_plugin_skills`] vets them when the plugin loads, so
//!   `LoadedPlugin::metadata.skills` holds only skills deckwatch can serve;
//!   each one it refuses is a plugin event.
//!
//! [`registry`] puts them together from the loaded plugins on every request
//! (and caches the result until the loaded set changes), so a plugin's skills
//! go away as soon as it's disabled, unloaded or reloaded without them.
//! Built-in skills win over plugin skills with the same name, and the first
//! plugin that sends a name (in load order, which is the settings order)
//! wins over later ones, including another configured instance of the same
//! plugin. At most [`MAX_SERVED`] skills are served.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock, Mutex};

use deckwatch_plugin_sdk::skills::{self as plugin_skills, SkillError};
use mcp_k8s::mcp::revision::CacheScope;
use mcp_k8s::skills::{Skill, SkillRegistry};

use crate::plugin_events::{codes, host_event, SecretScrubber};
use crate::plugins::{EventSeverity, LoadedPlugin, PluginEvent, PluginSkill};

/// The skills bundled with mcp-k8s that deckwatch serves too.
pub const LIBRARY_SKILLS: &[&str] = &["safe-rollout"];

/// deckwatch's edits to the text of mcp-k8s's bundled skills: `(skill, file,
/// text, replacement)`.
///
/// safe-rollout sends an agent whose workload is already failing to
/// mcp-k8s's troubleshoot-workload skill, which deckwatch doesn't serve:
/// deckwatch's troubleshoot-app does that triage, and covers builds and
/// plugins too. A test checks that each edit still finds its text, so an
/// mcp-k8s upgrade that rewords it fails the tests.
pub const LIBRARY_EDITS: &[(&str, &str, &str, &str)] = &[(
    "safe-rollout",
    "SKILL.md",
    "the troubleshoot-workload skill",
    "the troubleshoot-app skill",
)];

/// deckwatch's own skills: `(name, [(path in the skill, content)])`, from
/// the repository's `skills/` directory. A test checks that every file there
/// is listed.
pub const OWN_SKILLS: &[(&str, &[(&str, &str)])] = &[
    (
        "app-status",
        &[("SKILL.md", include_str!("../../skills/app-status/SKILL.md"))],
    ),
    (
        "deploy-app",
        &[("SKILL.md", include_str!("../../skills/deploy-app/SKILL.md"))],
    ),
    (
        "gitops-builds",
        &[
            (
                "SKILL.md",
                include_str!("../../skills/gitops-builds/SKILL.md"),
            ),
            (
                "references/build-failures.md",
                include_str!("../../skills/gitops-builds/references/build-failures.md"),
            ),
        ],
    ),
    (
        "troubleshoot-app",
        &[(
            "SKILL.md",
            include_str!("../../skills/troubleshoot-app/SKILL.md"),
        )],
    ),
];

/// The most skills served at once, built-in ones included: MCP clients show
/// about 100 skills per server.
pub const MAX_SERVED: usize = 100;

/// The most skill entries read from one plugin's `metadata()`; the rest are
/// ignored, with a warning.
pub const MAX_PLUGIN_ENTRIES: usize = MAX_SERVED;

/// The most events [`check_plugin_skills`] reports for one plugin; one more
/// counts the rest.
const MAX_SKILL_EVENTS: usize = 10;

/// How long a client may reuse a skills result: plugin skills come and go
/// with the plugins. Private, like the other results built from the
/// settings.
const TTL_MS: u64 = 60_000;

/// The built-in skills, in order: mcp-k8s's, then deckwatch's own. They're
/// valid (the tests check); one that weren't would be left out, with an
/// error log.
pub fn built_in() -> &'static [Skill] {
    static BUILT_IN: LazyLock<Vec<Skill>> = LazyLock::new(|| {
        let mut skills = Vec::new();
        let mut library = SkillRegistry::new();
        for name in LIBRARY_SKILLS {
            let skill = library
                .add_bundled(name)
                .and_then(|()| library.get(name).map(with_edits).transpose());
            match skill {
                Ok(skill) => skills.extend(skill),
                Err(e) => tracing::error!(skill = name, error = %e, "built-in skill not served"),
            }
        }
        for (name, files) in OWN_SKILLS {
            match Skill::from_files(name, files.iter().copied()) {
                Ok(skill) => skills.push(skill),
                Err(e) => tracing::error!(skill = name, error = %e, "built-in skill not served"),
            }
        }
        skills
    });
    &BUILT_IN
}

/// `bundled`, one of mcp-k8s's skills, with deckwatch's [`LIBRARY_EDITS`] to
/// it.
fn with_edits(bundled: &Skill) -> Result<Skill, mcp_k8s::skills::SkillError> {
    let files = bundled.files().map(|file| {
        let text = LIBRARY_EDITS
            .iter()
            .filter(|(skill, path, ..)| *skill == bundled.name() && *path == file.path())
            .fold(file.text().to_string(), |text, (.., from, to)| {
                text.replace(from, to)
            });
        (file.path().to_string(), text)
    });
    Skill::from_files(bundled.path(), files)
}

/// Whether a built-in skill has this name.
pub fn is_built_in(name: &str) -> bool {
    LIBRARY_SKILLS.contains(&name) || OWN_SKILLS.iter().any(|(own, _)| *own == name)
}

/// The skill mcp-k8s's engine builds from a plugin skill, with the same
/// checks it applies to every skill it serves.
fn engine_skill(skill: &PluginSkill) -> Result<Skill, mcp_k8s::skills::SkillError> {
    Skill::from_files(
        &skill.name,
        skill
            .files
            .iter()
            .map(|file| (file.path.as_str(), file.content.as_str())),
    )
}

/// The skills of a plugin whose `metadata.name` is `plugin_name` that deckwatch
/// can serve, in order, and a warning event for each one it can't:
///
/// - the SDK's rules (`PluginSkill::validate`: the `<plugin_name>-` prefix,
///   the frontmatter, paths, sizes, ...) and the engine's own checks
///   (`plugin.output_invalid`);
/// - a built-in skill's name (`plugin.policy_rejected`): the built-in one is
///   served;
/// - the rules about a plugin's skills together (`skills::validate`): of two
///   skills with the same name only the first is kept, and over
///   `MAX_PLUGIN_BYTES` none is (`plugin.output_invalid`).
///
/// Event messages quote names the way `{:?}` does, and pass `scrubber`.
pub fn check_plugin_skills(
    plugin_name: &str,
    skills: Vec<PluginSkill>,
    scrubber: &SecretScrubber,
) -> (Vec<PluginSkill>, Vec<PluginEvent>) {
    let mut problems: Vec<(&'static str, String)> = Vec::new();
    let mut kept = Vec::new();
    for skill in skills {
        if let Err(errors) = skill.validate(plugin_name) {
            problems.push((codes::OUTPUT_INVALID, not_served(&skill.name, &errors)));
        } else if let Err(e) = engine_skill(&skill) {
            problems.push((
                codes::OUTPUT_INVALID,
                format!("skill {:?} isn't served: {e}", skill.name),
            ));
        } else if is_built_in(&skill.name) {
            problems.push((
                codes::POLICY_REJECTED,
                format!(
                    "skill {:?} isn't served: deckwatch has a built-in skill with that name",
                    skill.name
                ),
            ));
        } else {
            kept.push(skill);
        }
    }

    if let Err(errors) = plugin_skills::validate(plugin_name, &kept) {
        let duplicates = errors
            .iter()
            .any(|e| matches!(e, SkillError::DuplicateName { .. }));
        if duplicates {
            let mut seen = BTreeSet::new();
            let mut first = Vec::new();
            for skill in kept {
                if seen.insert(skill.name.clone()) {
                    first.push(skill);
                } else {
                    problems.push((
                        codes::OUTPUT_INVALID,
                        format!(
                            "skill {:?} isn't served: the plugin sends another skill with that \
                             name, and the first one is served",
                            skill.name
                        ),
                    ));
                }
            }
            kept = first;
        }
        // Dropping duplicates may have brought the total under the limit.
        if let Err(errors) = plugin_skills::validate(plugin_name, &kept) {
            for e in errors {
                problems.push((
                    codes::OUTPUT_INVALID,
                    format!("the plugin's skills aren't served: {e}"),
                ));
            }
            kept.clear();
        }
    }

    let total = problems.len();
    let mut events: Vec<PluginEvent> = problems
        .into_iter()
        .take(MAX_SKILL_EVENTS)
        .map(|(code, message)| host_event(EventSeverity::Warning, code, message, scrubber))
        .collect();
    if total > MAX_SKILL_EVENTS {
        events.push(host_event(
            EventSeverity::Warning,
            codes::OUTPUT_INVALID,
            format!(
                "{} more problems with the plugin's skills aren't listed",
                total - MAX_SKILL_EVENTS
            ),
            scrubber,
        ));
    }
    (kept, events)
}

/// `skill {name:?} isn't served: <every rule it breaks>`.
fn not_served(name: &str, errors: &[SkillError]) -> String {
    let rules: Vec<String> = errors.iter().map(ToString::to_string).collect();
    format!("skill {name:?} isn't served: {}", rules.join("; "))
}

/// What identifies a loaded set of plugins' skills, cheaply: each plugin's
/// name, binary and load time, and its skills' names and sizes.
type Fingerprint = Vec<(String, String, String, Vec<(String, usize, usize)>)>;

fn fingerprint(plugins: &[LoadedPlugin]) -> Fingerprint {
    plugins
        .iter()
        .map(|p| {
            let skills = p
                .metadata
                .skills
                .iter()
                .map(|s| {
                    let bytes = s.files.iter().map(|f| f.content.len()).sum();
                    (s.name.clone(), s.files.len(), bytes)
                })
                .collect();
            (
                p.name.clone(),
                p.sha256.clone(),
                p.loaded_at.clone(),
                skills,
            )
        })
        .collect()
}

/// The skills to serve with `plugins` loaded (in load order): the built-in
/// ones, then each plugin's. Built once per loaded set and shared.
pub fn registry(plugins: &[LoadedPlugin]) -> Arc<SkillRegistry> {
    static CACHE: RegistryCache = RegistryCache(Mutex::new(None));
    CACHE.get(plugins)
}

/// The registry built for the last loaded set of plugins.
#[derive(Default)]
struct RegistryCache(Mutex<Option<(Fingerprint, Arc<SkillRegistry>)>>);

impl RegistryCache {
    /// The registry for `plugins`: the cached one if they're the set it was
    /// built for, else a new one, which replaces it.
    fn get(&self, plugins: &[LoadedPlugin]) -> Arc<SkillRegistry> {
        let key = fingerprint(plugins);
        let mut cache = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached, registry)) = cache.as_ref() {
            if *cached == key {
                return registry.clone();
            }
        }
        let registry = Arc::new(compose(plugins));
        *cache = Some((key, registry.clone()));
        registry
    }
}

/// Build the registry: the built-in skills, then each plugin's skills, the
/// first with a name winning, up to [`MAX_SERVED`]. What's left out is
/// logged as a warning.
pub fn compose(plugins: &[LoadedPlugin]) -> SkillRegistry {
    let mut registry = SkillRegistry::new()
        .with_ttl_ms(TTL_MS)
        .with_cache_scope(CacheScope::Private);
    // Who serves each name: "deckwatch" for the built-in skills, else the
    // plugin's configured name.
    let mut served_by: BTreeMap<String, String> = BTreeMap::new();
    for skill in built_in() {
        if registry.add(skill.clone()).is_ok() {
            served_by.insert(skill.name().to_string(), "deckwatch".to_string());
        }
    }
    let mut over_limit: Vec<String> = Vec::new();
    for plugin in plugins {
        for skill in &plugin.metadata.skills {
            if let Some(owner) = served_by.get(&skill.name) {
                tracing::warn!(
                    plugin = %plugin.name,
                    skill = %skill.name,
                    served_by = %owner,
                    "plugin skill not served: another plugin, or deckwatch, already serves a \
                     skill with that name"
                );
                continue;
            }
            if registry.len() >= MAX_SERVED {
                over_limit.push(format!("{}/{}", plugin.name, skill.name));
                continue;
            }
            let added = engine_skill(skill)
                .map_err(|e| e.to_string())
                .and_then(|s| registry.add(s).map_err(|e| e.to_string()));
            match added {
                Ok(()) => {
                    served_by.insert(skill.name.clone(), plugin.name.clone());
                }
                Err(error) => tracing::warn!(
                    plugin = %plugin.name,
                    skill = %skill.name,
                    %error,
                    "plugin skill not served"
                ),
            }
        }
    }
    if !over_limit.is_empty() {
        tracing::warn!(
            limit = MAX_SERVED,
            count = over_limit.len(),
            skills = %over_limit.join(", "),
            "plugin skills over the limit of served skills are not served"
        );
    }
    registry
}

// ---------------------------------------------------------------------------
// Prompt steering: the server instructions and, for clients that can load
// skills, tool descriptions point at the skills; the rules stay for clients
// without skills support.
// ---------------------------------------------------------------------------

/// The rules at the top of the server instructions (`initialize` and
/// `server/discover`). Platform decisions, not admin-configurable; every
/// client gets them, with skills support or without.
pub const RULES: &str = "Rules for this deckwatch server:
- Check actual usage with get_metrics before recommending CPU or memory limit increases, \
never from the deployment's configuration alone.
- GitOps (set_gitops) needs an HTTPS repository URL, never SSH (git@).
- Secrets are namespace-scoped: never reference or reuse a Secret from another namespace. \
An application that needs credentials gets its own Secret in its own namespace.
- When the AWS RDS plugin is enabled for an application, don't add IRSA annotations \
(eks.amazonaws.com/role-arn) to service accounts yourself: the plugin manages them through \
provision_resource.";

/// The pointers to the skills, after [`RULES`].
pub const SKILL_POINTERS: &str = "Skills: if your client supports MCP skills, load the \
matching one first:
- deploy-app: before deploying or exposing an application;
- app-status: for a health check of an application;
- troubleshoot-app: when an application, its build or a plugin is failing;
- gitops-builds: to set up GitOps, or run, watch or fix builds;
- safe-rollout: before changing a running workload (image, env, config, resources, probes).
Enabled plugins may add skills named after the plugin.";

/// mcp-k8s's guidance for its tools (`mcp_k8s::mcp::SERVER_INSTRUCTIONS`),
/// shortened so the instructions fit clients' limits: prefer the typed
/// tools, report a workload-policy rejection instead of working around it,
/// and use `apply_manifest` only on the user's explicit request.
pub const KUBERNETES_TOOLS: &str = "Kubernetes tools: change the cluster with the typed \
create_* and update_* tools. Writes are checked against a workload policy; a rejection names \
the setting that would allow it: report it, don't work around it with another tool. \
apply_manifest, if enabled, skips the policy: use it only when the user explicitly asks for a \
raw manifest to be applied, after showing them the full manifest and getting their \
confirmation.";

/// Whether the client asking can load skills: deckwatch serves them on
/// protocol revision 2026-07-28 only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skills {
    /// 2026-07-28: the Skills extension is served.
    Served,
    /// 2025-11-25: no skills.
    NotServed,
}

/// Short pointers from tool descriptions to the skill for the task, by tool
/// name. Only clients that can load skills ([`Skills::Served`]) get them;
/// the instructions' [`SKILL_POINTERS`], which every client gets, say "if
/// your client supports MCP skills".
pub const TOOL_HINTS: &[(&str, &str)] = &[
    (
        "create_application",
        "Before deploying an application, load the deploy-app skill.",
    ),
    (
        "create_ingress",
        "To deploy or expose an application, load the deploy-app skill.",
    ),
    (
        "get_application",
        "For a health check of an application, use the app-status skill; to diagnose a \
         failing one, troubleshoot-app.",
    ),
    (
        "set_gitops",
        "To set up GitOps and run builds, load the gitops-builds skill.",
    ),
    (
        "trigger_build",
        "To watch builds or fix a failed one, load the gitops-builds skill.",
    ),
    (
        "update_deployment",
        "Before changing a running workload, load the safe-rollout skill.",
    ),
];

/// `tool` with its skill pointer from [`TOOL_HINTS`] appended to its
/// description, if it has one.
pub fn with_skill_hint(mut tool: serde_json::Value) -> serde_json::Value {
    let Some(hint) = tool["name"]
        .as_str()
        .and_then(|name| TOOL_HINTS.iter().find(|(t, _)| *t == name))
        .map(|(_, hint)| *hint)
    else {
        return tool;
    };
    if let Some(description) = tool["description"].as_str() {
        tool["description"] = serde_json::Value::String(format!("{description} {hint}"));
    }
    tool
}

#[cfg(test)]
#[path = "mcp_skills_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "mcp_plugin_skills_tests.rs"]
mod plugin_skills_tests;
