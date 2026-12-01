//! Plugin skills end to end, through the real `/mcp` handler and a real
//! (fixture) plugin: `enable_plugin` loads the plugin, its valid skills are
//! served over the Skills extension, the ones deckwatch refuses come back as
//! plugin events, and `disable_plugin` takes the skills away.

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::Json;
use serde_json::{json, Value};

use crate::handlers::mcp::{handle_mcp, JsonRpcRequest};
use crate::handlers::settings;
use crate::plugin_fixture::{serve_bytes, test_state, Behavior, FixturePlugin};
use crate::state::AppState;

const OPT_IN_MD: &str = "---\nname: vault-opt-in\ndescription: Opt a Deployment in to Vault. Use when an app needs VAULT_ADDR.\n---\n# Steps\n";
const UNPREFIXED_MD: &str = "---\nname: rotate-secrets\ndescription: Rotate secrets.\n---\n";

/// `metadata()` of the `vault` plugin: a config field, one valid skill, one
/// malformed entry, and one skill without the `vault-` prefix.
fn metadata() -> String {
    json!({
        "name": "vault",
        "version": "1.0.0",
        "config_schema": [{"key": "VAULT_ADDR", "label": "Address", "field_type": "string"}],
        "skills": [
            {"name": "vault-opt-in", "files": [{"path": "SKILL.md", "content": OPT_IN_MD}]},
            {"name": 42},
            {"name": "rotate-secrets", "files": [{"path": "SKILL.md", "content": UNPREFIXED_MD}]},
        ],
    })
    .to_string()
}

async fn post(state: &AppState, message: Value) -> Value {
    let mut headers = HeaderMap::new();
    if message["params"]["_meta"].is_object() {
        headers.insert("mcp-protocol-version", "2026-07-28".parse().unwrap());
        headers.insert(
            "mcp-method",
            message["method"].as_str().unwrap().parse().unwrap(),
        );
    }
    let request: JsonRpcRequest = serde_json::from_value(message).unwrap();
    let response = handle_mcp(State(state.clone()), headers, Json(request))
        .await
        .into_response();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

/// A 2025-11-25 `tools/call`'s text.
async fn call(state: &AppState, tool: &str, arguments: Value) -> String {
    let resp = post(
        state,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
               "params": {"name": tool, "arguments": arguments}}),
    )
    .await;
    resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{tool}: {resp}"))
        .to_string()
}

/// The names of the skills a 2026-07-28 `skills/list` returns.
async fn served(state: &AppState) -> Vec<String> {
    let resp = post(
        state,
        json!({"jsonrpc": "2.0", "id": 2, "method": "skills/list", "params": {"_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
        }}}),
    )
    .await;
    resp["result"]["skills"]
        .as_array()
        .unwrap_or_else(|| panic!("{resp}"))
        .iter()
        .map(|s| s["frontmatter"]["name"].as_str().unwrap().to_string())
        .collect()
}

/// Configure the plugin at `url` under each of `names`, disabled.
async fn configure(state: &AppState, url: &str, names: &[&str]) {
    let mut s = settings::load_settings_from_db(state).await;
    s.plugins = names
        .iter()
        .map(|name| settings::PluginConfig {
            name: name.to_string(),
            enabled: false,
            source: settings::PluginSource::Url { url: url.into() },
            token_secret: None,
            allowed_hosts: vec![],
            config: Default::default(),
            inherit_env_keys: vec![],
            inherit_env_file_keys: Default::default(),
            sha256: None,
            mcp_tuning: Default::default(),
        })
        .collect();
    settings::upsert_settings_to_db_pub(&state.db, &s)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_plugins_skills_are_served_while_it_is_enabled() {
    let plugin = FixturePlugin::new()
        .export("metadata", Behavior::output(metadata()))
        .export("apply", Behavior::output("{}"));
    let url = serve_bytes(plugin.wasm()).await;
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), vec![], None).await;
    // The configured name isn't the prefix: metadata.name ("vault") is.
    configure(&state, &url, &["vault-prod"]).await;
    assert!(!served(&state).await.contains(&"vault-opt-in".to_string()));

    let text = call(&state, "enable_plugin", json!({"name": "vault-prod"})).await;
    assert!(text.contains("\"loaded\":true"), "{text}");
    // One bad skill costs only itself: the metadata, config schema included,
    // still loads, and what deckwatch refused comes back as plugin events.
    assert!(
        text.contains(
            "- [warning] vault-prod (metadata): plugin.output_invalid: ignored a malformed \
             skill: skills[1].name: invalid type: integer `42`, expected a string"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "- [warning] vault-prod (metadata): plugin.output_invalid: skill \"rotate-secrets\" \
             isn't served: skill \"rotate-secrets\": the name must start with \"vault-\""
        ),
        "{text}"
    );
    {
        let loaded = state.plugins.read().await;
        assert_eq!(loaded[0].metadata.config_schema.len(), 1);
        let names: Vec<&str> = loaded[0]
            .metadata
            .skills
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(names, ["vault-opt-in"]);
    }
    let names = served(&state).await;
    assert!(names.contains(&"vault-opt-in".to_string()), "{names:?}");
    assert!(!names.contains(&"rotate-secrets".to_string()), "{names:?}");
    assert_eq!(names.len(), 6);

    call(&state, "disable_plugin", json!({"name": "vault-prod"})).await;
    let names = served(&state).await;
    assert!(!names.contains(&"vault-opt-in".to_string()), "{names:?}");
    assert_eq!(names.len(), 5);
}

/// Two configured instances of one plugin send the same skills: one copy is
/// served, and the other instance still loads.
#[tokio::test]
async fn two_instances_of_a_plugin_serve_one_copy_of_its_skills() {
    let plugin = FixturePlugin::new()
        .export("metadata", Behavior::output(metadata()))
        .export("apply", Behavior::output("{}"));
    let url = serve_bytes(plugin.wasm()).await;
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), vec![], None).await;
    configure(&state, &url, &["vault-east", "vault-west"]).await;

    for name in ["vault-east", "vault-west"] {
        let text = call(&state, "enable_plugin", json!({"name": name})).await;
        assert!(text.contains("\"loaded\":true"), "{name}: {text}");
    }
    assert_eq!(state.plugins.read().await.len(), 2);
    let names = served(&state).await;
    assert_eq!(
        names.iter().filter(|n| *n == "vault-opt-in").count(),
        1,
        "{names:?}"
    );

    // With the first instance disabled, the second one's copy is served.
    call(&state, "disable_plugin", json!({"name": "vault-east"})).await;
    assert!(served(&state).await.contains(&"vault-opt-in".to_string()));
}
