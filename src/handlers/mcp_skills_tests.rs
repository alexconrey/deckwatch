use std::collections::BTreeMap;

use mcp_k8s::skills::lint;
use serde_json::{json, Value};

use super::*;
use crate::handlers::mcp_guardrails::McpGuardrails;
use crate::plugin_fixture::FixturePlugin;

/// Every tool an agent can see, as `tools/list` lists them with every
/// guardrail switch on: deckwatch's own tools, the mcp-k8s tools it passes
/// through, and the ones it replaces. As 2026-07-28 clients see them, with
/// the skill hints.
fn every_listed_tool() -> Vec<Value> {
    let perms = McpGuardrails {
        apply_manifest_enabled: true,
        secret_decode_enabled: true,
        ..Default::default()
    }
    .permissions();
    crate::handlers::mcp::listed_tools(&perms, true, Skills::Served)
}

/// A `SKILL.md` for a skill named `name`.
fn skill_md(name: &str) -> String {
    format!("---\nname: {name}\ndescription: Do {name}. Use when testing.\n---\n\n# {name}\n")
}

fn plugin_skill(name: &str) -> PluginSkill {
    PluginSkill::new(name).with_file("SKILL.md", skill_md(name))
}

/// A loaded plugin named `configured` (in settings) whose metadata is named
/// `metadata_name` and has `skills`.
fn loaded(configured: &str, metadata_name: &str, skills: Vec<PluginSkill>) -> LoadedPlugin {
    let mut plugin = FixturePlugin::new().loaded(configured);
    plugin.metadata.name = metadata_name.to_string();
    plugin.metadata.skills = skills;
    plugin
}

fn check(plugin_name: &str, skills: Vec<PluginSkill>) -> (Vec<String>, Vec<PluginEvent>) {
    let (kept, events) = check_plugin_skills(plugin_name, skills, &SecretScrubber::default());
    (kept.into_iter().map(|s| s.name).collect(), events)
}

// --- Built-in skills ----------------------------------------------------------

#[test]
fn the_built_in_skills_are_served() {
    let names: Vec<&str> = built_in().iter().map(|s| s.name()).collect();
    assert_eq!(
        names,
        [
            "safe-rollout",
            "app-status",
            "deploy-app",
            "gitops-builds",
            "troubleshoot-app"
        ]
    );
    for name in names {
        assert!(is_built_in(name), "{name}");
    }
    assert!(!is_built_in("troubleshoot-workload"));
}

/// The lint CI runs on mcp-k8s's own skills: host size limits, Agent Skills
/// frontmatter fields, references that resolve inside the skill, and every
/// tool a skill names in inline code being a tool (or a tool argument)
/// deckwatch lists.
#[test]
fn the_built_in_skills_are_lint_clean_against_deckwatchs_tools() {
    let tools = every_listed_tool();
    assert!(tools.len() > 200, "{}", tools.len());
    for skill in built_in() {
        let issues = lint::check(skill, &tools);
        assert!(issues.is_empty(), "{}: {issues:#?}", skill.name());
    }
}

/// mcp-k8s's safe-rollout sends an agent whose workload is already failing
/// to its troubleshoot-workload skill, which deckwatch doesn't serve.
/// deckwatch's copy points at troubleshoot-app instead, and is otherwise
/// mcp-k8s's text.
#[test]
fn safe_rollout_points_at_troubleshoot_app() {
    let mut library = SkillRegistry::new();
    library.add_bundled("safe-rollout").unwrap();
    let bundled = library.get("safe-rollout").unwrap();
    let served = built_in()
        .iter()
        .find(|s| s.name() == "safe-rollout")
        .unwrap();

    // Each edit still finds its text in the skill mcp-k8s bundles.
    for (skill, path, from, _) in LIBRARY_EDITS {
        assert!(LIBRARY_SKILLS.contains(skill), "{skill}");
        let text = library.get(skill).unwrap().file(path).unwrap().text();
        assert_eq!(text.matches(from).count(), 1, "{skill}/{path}: {from:?}");
    }

    let text = served.file("SKILL.md").unwrap().text();
    assert!(!text.contains("troubleshoot-workload"), "{text}");
    assert!(
        text.contains("If it's already failing, use the troubleshoot-app skill first."),
        "{text}"
    );
    let original = bundled.file("SKILL.md").unwrap().text();
    assert_eq!(
        text,
        original.replace(
            "the troubleshoot-workload skill",
            "the troubleshoot-app skill"
        )
    );
    // Its other files, and its frontmatter, are mcp-k8s's.
    for file in bundled.files().filter(|f| f.path() != "SKILL.md") {
        assert_eq!(served.file(file.path()).unwrap().text(), file.text());
    }
    assert_eq!(served.files().count(), bundled.files().count());
    assert_eq!(served.frontmatter(), bundled.frontmatter());
}

/// A skill that sends the agent to another one ("follow the gitops-builds
/// skill") names one deckwatch serves.
#[test]
fn the_built_in_skills_point_only_at_served_skills() {
    let mut pointers: Vec<(&str, &str)> = Vec::new();
    for skill in built_in() {
        for file in skill.files() {
            let words: Vec<&str> = file.text().split_whitespace().collect();
            for pair in words.windows(2) {
                if !pair[1].starts_with("skill") {
                    continue;
                }
                let name = pair[0].trim_matches(|c: char| !c.is_ascii_alphanumeric());
                let kebab = name.contains('-')
                    && name
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
                if kebab {
                    assert!(
                        is_built_in(name),
                        "{}/{} points at the {name} skill, which deckwatch doesn't serve",
                        skill.name(),
                        file.path()
                    );
                    pointers.push((skill.name(), name));
                }
            }
        }
    }
    for pointer in [
        ("safe-rollout", "troubleshoot-app"),
        ("troubleshoot-app", "safe-rollout"),
        ("deploy-app", "gitops-builds"),
    ] {
        assert!(pointers.contains(&pointer), "{pointer:?} in {pointers:?}");
    }
}

/// Each description says what the skill does and when to pick it.
#[test]
fn the_built_in_skills_say_when_to_use_them() {
    for skill in built_in() {
        assert!(
            skill.description().contains("Use when"),
            "{}: {}",
            skill.name(),
            skill.description()
        );
    }
}

/// Every file under the repository's `skills/` is embedded, with the same
/// bytes, and nothing else is.
#[test]
fn every_file_under_skills_is_embedded() {
    fn walk(dir: &std::path::Path, root: &std::path::Path, out: &mut BTreeMap<String, String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, root, out);
            } else {
                let relative = path.strip_prefix(root).unwrap().to_str().unwrap();
                out.insert(
                    relative.replace('\\', "/"),
                    std::fs::read_to_string(&path).unwrap(),
                );
            }
        }
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("skills");
    let mut on_disk = BTreeMap::new();
    walk(&root, &root, &mut on_disk);
    let embedded: BTreeMap<String, String> = OWN_SKILLS
        .iter()
        .flat_map(|(name, files)| {
            files
                .iter()
                .map(move |(path, text)| (format!("{name}/{path}"), text.to_string()))
        })
        .collect();
    assert_eq!(
        embedded.keys().collect::<Vec<_>>(),
        on_disk.keys().collect::<Vec<_>>()
    );
    assert_eq!(embedded, on_disk);
}

// --- Plugin skills, checked when the plugin loads ----------------------------

#[test]
fn a_plugins_valid_skills_are_kept() {
    let skills = vec![
        plugin_skill("vault-opt-in"),
        plugin_skill("vault-rotate")
            .with_file("references/steps.md", "# Steps\n")
            .with_file("SCRIPTS.md", "# Scripts\n"),
    ];
    let (kept, events) = check("vault", skills);
    assert_eq!(kept, ["vault-opt-in", "vault-rotate"]);
    assert!(events.is_empty(), "{events:?}");
    assert_eq!(check("vault", vec![]), (vec![], vec![]));
}

/// The prefix is the plugin's `metadata.name`, and a skill that breaks a rule
/// is left out with a warning naming every rule it breaks.
#[test]
fn a_skill_that_breaks_the_rules_is_left_out_with_a_warning() {
    let skills = vec![
        plugin_skill("vault-opt-in"),
        plugin_skill("other-thing"),
        PluginSkill::new("vault-empty"),
        PluginSkill::new("vault-bad-path")
            .with_file("SKILL.md", skill_md("vault-bad-path"))
            .with_file("../outside.md", "x"),
    ];
    let (kept, events) = check("vault", skills);
    assert_eq!(kept, ["vault-opt-in"]);
    assert_eq!(events.len(), 3, "{events:?}");
    for e in &events {
        assert_eq!(e.code, codes::OUTPUT_INVALID);
        assert_eq!(e.severity, EventSeverity::Warning);
    }
    assert!(
        events[0]
            .message
            .starts_with("skill \"other-thing\" isn't served")
            && events[0].message.contains("\"vault-\""),
        "{}",
        events[0].message
    );
    assert!(
        events[1].message.contains("SKILL.md"),
        "{}",
        events[1].message
    );
    assert!(
        events[2].message.contains("../outside.md"),
        "{}",
        events[2].message
    );
}

/// The SDK doesn't parse YAML; mcp-k8s's engine does, and it's what serves
/// the skill, so its verdict counts too.
#[test]
fn a_skill_the_engine_refuses_is_left_out() {
    let md = "---\nname: vault-opt-in\ndescription: Opt in.\nmetadata: 5\n---\n";
    let skill = PluginSkill::new("vault-opt-in").with_file("SKILL.md", md);
    assert_eq!(skill.validate("vault"), Ok(()), "the SDK accepts it");
    let (kept, events) = check("vault", vec![skill]);
    assert!(kept.is_empty());
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].code, codes::OUTPUT_INVALID);
    assert!(
        events[0].message.contains("metadata"),
        "{}",
        events[0].message
    );
}

/// A plugin named `deploy` could send `deploy-app`: deckwatch's own wins.
#[test]
fn a_built_in_name_is_refused() {
    let (kept, events) = check(
        "deploy",
        vec![plugin_skill("deploy-app"), plugin_skill("deploy-canary")],
    );
    assert_eq!(kept, ["deploy-canary"]);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].code, codes::POLICY_REJECTED);
    assert!(
        events[0].message.contains("built-in"),
        "{}",
        events[0].message
    );
}

#[test]
fn of_two_skills_with_one_name_the_first_is_kept() {
    let mut second = plugin_skill("vault-opt-in");
    second.files.push(deckwatch_plugin_sdk::SkillFile::new(
        "references/more.md",
        "more",
    ));
    let (kept, events) = check(
        "vault",
        vec![
            plugin_skill("vault-opt-in"),
            second,
            plugin_skill("vault-b"),
        ],
    );
    assert_eq!(kept, ["vault-opt-in", "vault-b"]);
    assert_eq!(events.len(), 1);
    assert!(
        events[0].message.contains("the first one is served"),
        "{}",
        events[0].message
    );
}

/// `MAX_PLUGIN_BYTES` is for all of a plugin's skills: over it, none is
/// served.
#[test]
fn a_plugin_over_its_byte_budget_serves_no_skill() {
    let big = "x".repeat(99_000);
    let skill = |name: &str| {
        let mut s = plugin_skill(name);
        for i in 0..4 {
            s = s.with_file(format!("references/part{i}.md"), big.clone());
        }
        s
    };
    let skills = vec![skill("vault-a"), skill("vault-b"), skill("vault-c")];
    for s in &skills {
        assert_eq!(s.validate("vault"), Ok(()), "each skill is fine alone");
    }
    let (kept, events) = check("vault", skills);
    assert!(kept.is_empty());
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(
        events[0]
            .message
            .contains(&plugin_skills::MAX_PLUGIN_BYTES.to_string())
            || events[0].message.contains("bytes"),
        "{}",
        events[0].message
    );
}

#[test]
fn the_warnings_are_capped() {
    let skills: Vec<PluginSkill> = (0..25).map(|i| plugin_skill(&format!("x-{i}"))).collect();
    let (kept, events) = check("vault", skills);
    assert!(kept.is_empty());
    assert_eq!(events.len(), MAX_SKILL_EVENTS + 1);
    assert_eq!(
        events.last().unwrap().message,
        format!(
            "{} more problems with the plugin's skills aren't listed",
            25 - MAX_SKILL_EVENTS
        )
    );
}

// --- What's served -------------------------------------------------------------

fn served(registry: &SkillRegistry) -> Vec<String> {
    registry.skills().map(|s| s.path().to_string()).collect()
}

fn text_of(registry: &SkillRegistry, skill: &str, path: &str) -> String {
    registry
        .get(skill)
        .and_then(|s| s.file(path))
        .map(|f| f.text().to_string())
        .unwrap_or_default()
}

#[test]
fn the_built_in_skills_are_always_served() {
    let registry = compose(&[]);
    assert_eq!(
        served(&registry),
        [
            "app-status",
            "deploy-app",
            "gitops-builds",
            "safe-rollout",
            "troubleshoot-app"
        ]
    );
}

#[test]
fn a_loaded_plugins_skills_are_served_with_the_built_in_ones() {
    let registry = compose(&[loaded(
        "vault-a",
        "vault",
        vec![plugin_skill("vault-opt-in")],
    )]);
    assert_eq!(registry.len(), 6);
    assert_eq!(
        text_of(&registry, "vault-opt-in", "SKILL.md"),
        skill_md("vault-opt-in")
    );
    let entry = registry.get("vault-opt-in").unwrap().entry();
    assert_eq!(entry["uri"], "skill://vault-opt-in/SKILL.md");
}

/// Load-time checks normally keep a built-in name out of a plugin's skills;
/// if one got through, the built-in skill is still the one served.
#[test]
fn a_built_in_skill_wins_over_a_plugins() {
    let mut fake = plugin_skill("deploy-app");
    fake.files[0].content = fake.files[0].content.replace("Do deploy-app", "Fake");
    let registry = compose(&[loaded("deploy", "deploy", vec![fake])]);
    assert_eq!(registry.len(), 5);
    assert_eq!(
        text_of(&registry, "deploy-app", "SKILL.md"),
        include_str!("../../skills/deploy-app/SKILL.md")
    );
}

/// Two plugins, or two configured instances of one plugin, that send the same
/// name: the first loaded (settings order) is served.
#[test]
fn the_first_plugin_with_a_name_wins() {
    let first = plugin_skill("vault-opt-in").with_file("references/who.md", "first");
    let second = plugin_skill("vault-opt-in").with_file("references/who.md", "second");
    for (a, b) in [("vault-a", "vault-b"), ("vault", "vault-mirror")] {
        let registry = compose(&[
            loaded(a, "vault", vec![first.clone()]),
            loaded(
                b,
                "vault",
                vec![second.clone(), plugin_skill("vault-extra")],
            ),
        ]);
        assert_eq!(
            text_of(&registry, "vault-opt-in", "references/who.md"),
            "first"
        );
        assert!(registry.get("vault-extra").is_some(), "{a}, {b}");
    }
}

#[test]
fn at_most_max_served_skills_are_served() {
    let skills: Vec<PluginSkill> = (0..150)
        .map(|i| plugin_skill(&format!("big-{i:03}")))
        .collect();
    let registry = compose(&[loaded("big", "big", skills)]);
    assert_eq!(registry.len(), MAX_SERVED);
    // The built-in skills, then the plugin's in order.
    assert!(registry.get("deploy-app").is_some());
    assert!(registry.get("big-000").is_some());
    assert!(registry
        .get(&format!("big-{:03}", MAX_SERVED - 6))
        .is_some());
    assert!(registry
        .get(&format!("big-{:03}", MAX_SERVED - 5))
        .is_none());
}

/// The registry follows the loaded plugins: the same set shares one
/// registry, and a plugin that goes away takes its skills with it.
#[test]
fn the_registry_follows_the_loaded_plugins() {
    let cache = RegistryCache::default();
    let vault = loaded("vault-a", "vault", vec![plugin_skill("vault-opt-in")]);
    let with = cache.get(std::slice::from_ref(&vault));
    assert!(with.get("vault-opt-in").is_some());
    assert!(Arc::ptr_eq(&with, &cache.get(std::slice::from_ref(&vault))));
    // Disabled or unloaded: its skills go.
    let without = cache.get(&[]);
    assert!(without.get("vault-opt-in").is_none());
    assert_eq!(without.len(), 5);
    // Reloaded (a new load, even of the same binary) with other skills.
    let mut reloaded = vault.clone();
    reloaded.loaded_at = "2026-12-01T00:00:01+00:00".to_string();
    reloaded.metadata.skills = vec![plugin_skill("vault-rotate")];
    let after = cache.get(&[reloaded]);
    assert!(after.get("vault-opt-in").is_none());
    assert!(after.get("vault-rotate").is_some());
    // The process-wide cache works the same way.
    assert!(registry(std::slice::from_ref(&vault))
        .get("vault-opt-in")
        .is_some());
}

// --- Steering --------------------------------------------------------------------

/// Claude Code reads the first 2,048 characters of a server's instructions
/// (and of each tool description) by default. deckwatch's fixed text stays
/// well inside that, so the operator's global guidance and the plugin
/// blocks have room, and the rules and skill pointers come first.
#[test]
fn the_fixed_instructions_fit_clients_limits() {
    let fixed = [RULES, SKILL_POINTERS, KUBERNETES_TOOLS].join("\n\n");
    assert!(
        fixed.chars().count() <= 1_600,
        "{} characters",
        fixed.chars().count()
    );
    assert!(
        [RULES, SKILL_POINTERS].join("\n\n").chars().count() <= 1_100,
        "rules and pointers"
    );
}

/// The essential rules stay, for every client, and every built-in skill is
/// pointed at.
#[test]
fn the_instructions_keep_the_rules_and_point_at_every_skill() {
    for rule in [
        "get_metrics",
        "HTTPS",
        "never SSH",
        "namespace-scoped",
        "eks.amazonaws.com/role-arn",
        "provision_resource",
    ] {
        assert!(RULES.contains(rule), "{rule}");
    }
    for skill in built_in() {
        assert!(
            SKILL_POINTERS.contains(&format!("- {}: ", skill.name())),
            "{}",
            skill.name()
        );
    }
    for point in ["typed", "workload policy", "apply_manifest", "confirmation"] {
        assert!(KUBERNETES_TOOLS.contains(point), "{point}");
    }
}

#[test]
fn tool_hints_point_at_real_skills_and_listed_tools() {
    let tools = every_listed_tool();
    let skill_names: Vec<&str> = built_in().iter().map(|s| s.name()).collect();
    for (tool, hint) in TOOL_HINTS {
        let listed = tools
            .iter()
            .find(|t| t["name"] == *tool)
            .unwrap_or_else(|| panic!("{tool} isn't listed"));
        let description = listed["description"].as_str().unwrap();
        assert!(description.ends_with(hint), "{tool}: {description}");
        assert!(
            skill_names
                .iter()
                .any(|s| hint.contains(&format!("{s} skill")) || hint.contains(&format!(", {s}."))),
            "{tool}: {hint}"
        );
    }
    assert_eq!(
        with_skill_hint(json!({"name": "list_pods", "description": "List pods."})),
        json!({"name": "list_pods", "description": "List pods."})
    );
}

#[test]
fn every_listed_tool_description_fits_clients_limits() {
    for tool in every_listed_tool() {
        let description = tool["description"].as_str().unwrap_or_default();
        assert!(
            description.chars().count() <= 2_048,
            "{}: {} characters",
            tool["name"],
            description.chars().count()
        );
    }
}

/// The order of the server instructions: deckwatch's rules and the skill
/// pointers, then the operator's global guidance, then the Kubernetes tool
/// guidance, plugin blocks and agent feedback.
#[tokio::test]
async fn the_rules_and_pointers_come_before_the_operators_guidance() {
    let dir = tempfile::tempdir().unwrap();
    let state = crate::plugin_fixture::test_state(dir.path(), vec![], None).await;
    let mut s = crate::handlers::settings::load_settings_from_db(&state).await;
    s.mcp_tuning.global = Some("Org guidance: name namespaces team-<name>.".to_string());
    s.agent_feedback_enabled = true;
    crate::handlers::settings::upsert_settings_to_db_pub(&state.db, &s)
        .await
        .unwrap();
    let text = crate::handlers::mcp::server_instructions(&state)
        .await
        .unwrap();
    let parts: Vec<&str> = text.split("\n\n").collect();
    assert_eq!(parts[0], RULES);
    assert_eq!(parts[1], SKILL_POINTERS);
    assert_eq!(parts[2], "Org guidance: name namespaces team-<name>.");
    assert_eq!(parts[3], KUBERNETES_TOOLS);
    assert!(parts[4].starts_with("Agent feedback is enabled."), "{text}");
    assert_eq!(parts.len(), 5, "{text}");
}
