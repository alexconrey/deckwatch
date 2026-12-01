//! Contract tests for the plugin wire types (#288).
//!
//! Plugins and deckwatch exchange deckwatch-plugin-sdk's types as JSON. These
//! tests pin what deckwatch does with them, so a change to the wire format
//! fails here instead of in a cluster:
//!
//! * plugin output deckwatch accepted (samples from its tests, fixtures and
//!   docs) parses to the same values, and output it refused is refused with
//!   the same message, the text of the `plugin.output_invalid` event;
//! * what deckwatch writes is the same, byte for byte: the input it sends
//!   plugins, the sidecars and events it stores, and the schema it serves
//!   (`GET /api/plugins`).
//!
//! `PluginResult`, `PluginMetadata` and `ResourceDeprovisionResult` are the
//! exception: deckwatch only reads them, from plugins, and never writes them
//! outside tests. For them, a populated value is compared as JSON (the same
//! keys and values, in any order), and an empty one byte for byte.
//!
//! Each type's populated sample lists every field, so a field added to a type
//! fails to compile here: add it to the samples.

use std::collections::HashMap;

use deckwatch_plugin_sdk as sdk;
use serde::Serialize;
use serde_json::{json, Value};

use super::*;

const TRACEPARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

/// A one-entry map, so that its JSON has a fixed order.
fn map(key: &str, value: &str) -> HashMap<String, String> {
    HashMap::from([(key.to_string(), value.to_string())])
}

/// `value` as deckwatch writes it.
fn written<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap()
}

/// What the call funnel reads from a plugin's raw output: the result and the
/// events, written back as JSON values so the defaults filled in show.
fn read<T: PluginOutput + Serialize>(raw: &str) -> (Value, Value) {
    let parsed = match parse_output::<T>(raw) {
        Ok(parsed) => parsed,
        Err(e) => panic!("{raw}: {e}"),
    };
    assert!(parsed.bad_events.is_empty(), "{:?}", parsed.bad_events);
    assert!(parsed.bad_skills.is_empty(), "{:?}", parsed.bad_skills);
    (
        serde_json::to_value(parsed.result).unwrap(),
        serde_json::to_value(parsed.events).unwrap(),
    )
}

/// The message the call funnel reports for output it can't read.
fn refused<T: PluginOutput>(raw: &str) -> String {
    match parse_output::<T>(raw) {
        Ok(_) => panic!("{raw} was accepted"),
        Err(e) => e,
    }
}

fn sidecar(name: &str, image: &str) -> SidecarSpec {
    SidecarSpec {
        name: name.to_string(),
        image: image.to_string(),
        ..Default::default()
    }
}

fn config_field(key: &str, field_type: ConfigFieldType) -> ConfigField {
    ConfigField {
        key: key.to_string(),
        label: key.to_string(),
        field_type,
        ..Default::default()
    }
}

fn event(severity: EventSeverity, code: &str, message: &str) -> PluginEvent {
    PluginEvent {
        severity,
        code: code.to_string(),
        message: message.to_string(),
        ..Default::default()
    }
}

fn object(api_version: &str, kind: &str, name: &str) -> KubernetesObjectRef {
    KubernetesObjectRef {
        api_version: api_version.to_string(),
        kind: kind.to_string(),
        name: name.to_string(),
    }
}

// ── Output deckwatch accepted ────────────────────────────────────────────────

/// `apply()` output from the funnel, deployment and `validate_plugin` tests.
#[test]
fn apply_output_deckwatch_accepted_still_parses() {
    let (result, events) = read::<PluginResult>(
        r#"{"env_vars":[{"name":"DB_HOST","value":"db"}],
            "warnings":["tag missing"],
            "events":[{"severity":"info","code":"fixture.ready","message":"configured"}]}"#,
    );
    assert_eq!(
        result,
        json!({
            "env_vars": [{"name": "DB_HOST", "value": "db"}],
            "sidecars": [],
            "kubernetes_resources": [],
            "outputs": {},
            "deployment_annotations": {},
            "deployment_labels": {},
            "warnings": ["tag missing"],
        })
    );
    assert_eq!(
        events,
        json!([{"severity": "info", "code": "fixture.ready", "message": "configured", "retryable": false}])
    );

    // Nothing at all.
    assert_eq!(
        read::<PluginResult>("{}"),
        (
            json!({
                "env_vars": [],
                "sidecars": [],
                "kubernetes_resources": [],
                "outputs": {},
                "deployment_annotations": {},
                "deployment_labels": {},
            }),
            json!([])
        )
    );

    // A ServiceAccount request without an IRSA role.
    let (result, _) = read::<PluginResult>(r#"{"wants_service_account":{"name":"aws-sa"}}"#);
    assert_eq!(
        result["wants_service_account"],
        json!({"name": "aws-sa", "irsa_role_arn": ""})
    );

    // Env vars from a Secret and a ConfigMap.
    let (result, _) = read::<PluginResult>(
        r#"{"env_vars":[
            {"name":"PLAIN","value":"x"},
            {"name":"FROM_SECRET","value_from":{"secret_key_ref":{"name":"db","key":"password"}}},
            {"name":"FROM_CM","value_from":{"config_map_key_ref":{"name":"cfg","key":"host"}}}
        ]}"#,
    );
    assert_eq!(
        result["env_vars"],
        json!([
            {"name": "PLAIN", "value": "x"},
            {"name": "FROM_SECRET", "value_from": {"secret_key_ref": {"name": "db", "key": "password"}}},
            {"name": "FROM_CM", "value_from": {"config_map_key_ref": {"name": "cfg", "key": "host"}}},
        ])
    );

    // A sidecar from an SDK before 0.10 (`cpu` and `memory`), one with
    // volumes, an init container, the remaining fields, and a key deckwatch
    // doesn't know (ignored).
    let (result, _) = read::<PluginResult>(
        r#"{"sidecars":[
                {"name":"redis","image":"redis:7","cpu":"100m","memory":"128Mi"},
                {"name":"agent","image":"agent:2","port":8080,
                 "env":[{"name":"MODE","value":"sidecar"}],
                 "cpu_request":"50m","memory_limit":"64Mi",
                 "volumes":[{"name":"shared","volume_type":"emptyDir","size_limit":"16Mi"},
                            {"name":"tls","volume_type":"secret","source_name":"agent-tls"}],
                 "volume_mounts":[{"name":"shared","mount_path":"/shared"}],
                 "primary_volume_mounts":[{"name":"shared","mount_path":"/var/agent","read_only":true,"sub_path":"out"}]}
            ],
            "init_containers":[{"name":"wait","image":"busybox:1.37"}],
            "kubernetes_resources":[{"apiVersion":"v1","kind":"ServiceAccount","metadata":{"name":"vault","namespace":"shop"}}],
            "service_account_name":"vault",
            "outputs":{"vault_role":"shop"},
            "deployment_annotations":{"myorg.io/vault-injected":"true"},
            "deployment_labels":{"myorg.io/managed-by-vault":"true"},
            "errors":["vault.token_missing: No Vault token is configured"],
            "some_future_field":{"ignored":true}}"#,
    );
    assert_eq!(
        result,
        json!({
            "env_vars": [],
            "sidecars": [
                {"name": "redis", "image": "redis:7", "env": [], "cpu": "100m", "memory": "128Mi",
                 "volumes": [], "volume_mounts": [], "primary_volume_mounts": []},
                {"name": "agent", "image": "agent:2", "env": [{"name": "MODE", "value": "sidecar"}],
                 "port": 8080, "cpu_request": "50m", "memory_limit": "64Mi",
                 "volumes": [
                     {"name": "shared", "volume_type": "emptyDir", "size_limit": "16Mi"},
                     {"name": "tls", "volume_type": "secret", "source_name": "agent-tls"},
                 ],
                 "volume_mounts": [{"name": "shared", "mount_path": "/shared", "read_only": false}],
                 "primary_volume_mounts": [
                     {"name": "shared", "mount_path": "/var/agent", "read_only": true, "sub_path": "out"},
                 ]},
            ],
            "kubernetes_resources": [
                {"apiVersion": "v1", "kind": "ServiceAccount", "metadata": {"name": "vault", "namespace": "shop"}},
            ],
            "service_account_name": "vault",
            "outputs": {"vault_role": "shop"},
            "deployment_annotations": {"myorg.io/vault-injected": "true"},
            "deployment_labels": {"myorg.io/managed-by-vault": "true"},
            "init_containers": [
                {"name": "wait", "image": "busybox:1.37", "env": [],
                 "volumes": [], "volume_mounts": [], "primary_volume_mounts": []},
            ],
            "errors": ["vault.token_missing: No Vault token is configured"],
        })
    );
}

/// `provision()` output from the application resource tests.
#[test]
fn provision_output_deckwatch_accepted_still_parses() {
    let (result, events) = read::<ResourceProvisionResult>(
        r#"{"state":{"DB_HOST":"db.internal"},"status":"Pending",
            "warnings":["tag CostCenter missing"],
            "events":[{"severity":"info","code":"aws.creating","message":"creating instance"}]}"#,
    );
    assert_eq!(
        result,
        json!({
            "state": {"DB_HOST": "db.internal"},
            "deployment_annotations": {},
            "sidecars": [],
            "kubernetes_resources": [],
            "errors": [],
            "warnings": ["tag CostCenter missing"],
            "status": "Pending",
        })
    );
    assert_eq!(
        events,
        json!([{"severity": "info", "code": "aws.creating", "message": "creating instance", "retryable": false}])
    );

    // An older plugin: no status, which reads as Pending.
    let (result, _) =
        read::<ResourceProvisionResult>(r#"{"state":{"DB_HOST":""},"errors":["instance stuck"]}"#);
    assert_eq!(
        result,
        json!({
            "state": {"DB_HOST": ""},
            "deployment_annotations": {},
            "sidecars": [],
            "kubernetes_resources": [],
            "errors": ["instance stuck"],
            "status": "Pending",
        })
    );

    // The remaining fields.
    let (result, _) = read::<ResourceProvisionResult>(
        r#"{"state":{"S3_BUCKET":"shop-uploads"},
            "deployment_annotations":{"deckwatch.io/aws-s3-bucket":"shop-uploads"},
            "sidecars":[{"name":"pgbouncer","image":"pgbouncer:1.23"}],
            "init_containers":[{"name":"migrate","image":"migrate:4"}],
            "kubernetes_resources":[{"apiVersion":"v1","kind":"ServiceAccount","metadata":{"name":"shop-sa","namespace":"shop"}}],
            "status":"Available",
            "retry_after_secs":300}"#,
    );
    assert_eq!(
        result,
        json!({
            "state": {"S3_BUCKET": "shop-uploads"},
            "deployment_annotations": {"deckwatch.io/aws-s3-bucket": "shop-uploads"},
            "sidecars": [{"name": "pgbouncer", "image": "pgbouncer:1.23", "env": [],
                          "volumes": [], "volume_mounts": [], "primary_volume_mounts": []}],
            "init_containers": [{"name": "migrate", "image": "migrate:4", "env": [],
                                 "volumes": [], "volume_mounts": [], "primary_volume_mounts": []}],
            "kubernetes_resources": [
                {"apiVersion": "v1", "kind": "ServiceAccount", "metadata": {"name": "shop-sa", "namespace": "shop"}},
            ],
            "errors": [],
            "status": "Available",
            "retry_after_secs": 300,
        })
    );
}

/// `deprovision()` output from the application resource tests and
/// docs/PLUGINS.md.
#[test]
fn deprovision_output_deckwatch_accepted_still_parses() {
    let (result, _) = read::<ResourceDeprovisionResult>(
        r#"{"message":"Bucket shop-uploads kept because it isn't empty",
            "errors":["could not delete the IAM role"]}"#,
    );
    assert_eq!(
        result,
        json!({
            "errors": ["could not delete the IAM role"],
            "message": "Bucket shop-uploads kept because it isn't empty",
        })
    );

    // docs/PLUGINS.md, "Deleting Kubernetes objects on deprovision".
    let (result, _) = read::<ResourceDeprovisionResult>(
        r#"{
          "errors": [],
          "message": "Deleted IAM role team-shop-rds",
          "delete_kubernetes_resources": [
            { "api_version": "batch/v1", "kind": "Job", "name": "shop-db-bootstrap-1a2b3c4d" },
            { "api_version": "v1", "kind": "ServiceAccount", "name": "shop-db-bootstrap" }
          ]
        }"#,
    );
    assert_eq!(
        result,
        json!({
            "errors": [],
            "message": "Deleted IAM role team-shop-rds",
            "delete_kubernetes_resources": [
                {"api_version": "batch/v1", "kind": "Job", "name": "shop-db-bootstrap-1a2b3c4d"},
                {"api_version": "v1", "kind": "ServiceAccount", "name": "shop-db-bootstrap"},
            ],
        })
    );

    // A `namespace` is ignored, and a missing field reads as empty.
    let (result, _) = read::<ResourceDeprovisionResult>(
        r#"{"delete_kubernetes_resources":[
            {"api_version":"v1","kind":"ServiceAccount","name":"x","namespace":"kube-system"},
            {"kind":"Job"}]}"#,
    );
    assert_eq!(
        result["delete_kubernetes_resources"],
        json!([
            {"api_version": "v1", "kind": "ServiceAccount", "name": "x"},
            {"api_version": "", "kind": "Job", "name": ""},
        ])
    );

    assert_eq!(
        read::<ResourceDeprovisionResult>("{}").0,
        json!({"errors": [], "message": ""})
    );
}

/// `metadata()` output from the plugin tests.
#[test]
fn metadata_deckwatch_accepted_still_parses() {
    // From before `config_schema`, `resources` and `min_deckwatch_version`.
    let (meta, _) = read::<PluginMetadata>(
        r#"{"name":"old-plugin","version":"0.1.0","description":"a legacy plugin",
            "provides":[],"depends_on":[],"optional_depends_on":[]}"#,
    );
    assert_eq!(
        meta,
        json!({
            "name": "old-plugin",
            "version": "0.1.0",
            "description": "a legacy plugin",
            "provides": [],
            "depends_on": [],
            "optional_depends_on": [],
            "config_schema": [],
            "resources": [],
            "mcp_tuning_fields": [],
        })
    );

    // A field type from a newer SDK reads as `unknown`.
    let (meta, _) = read::<PluginMetadata>(
        r#"{"name":"aws","config_schema":[
            {"key":"AWS_REGION","label":"Region","field_type":"string"},
            {"key":"RESOURCE_TAGS","label":"Tags","field_type":"key_value"},
            {"key":"FUTURE","label":"Future","field_type":"some_future_type"}]}"#,
    );
    assert_eq!(
        meta["config_schema"],
        json!([
            {"key": "AWS_REGION", "label": "Region", "description": "", "field_type": "string",
             "required": false, "options": []},
            {"key": "RESOURCE_TAGS", "label": "Tags", "description": "", "field_type": "key_value",
             "required": false, "options": []},
            {"key": "FUTURE", "label": "Future", "description": "", "field_type": "unknown",
             "required": false, "options": []},
        ])
    );

    // Everything, with an MCP tuning field that has no description.
    let (meta, _) = read::<PluginMetadata>(
        r#"{"name":"aws","version":"0.8.0","description":"AWS",
            "provides":["aws:iam-role"],"depends_on":["aws:credentials"],"optional_depends_on":["dns:zone"],
            "config_schema":[
                {"key":"AWS_SECRET_ACCESS_KEY","label":"Secret key","field_type":"secret",
                 "required":true,"env_source":"AWS_SECRET_ACCESS_KEY"},
                {"key":"SIZE","label":"Size","description":"Instance size","field_type":"select",
                 "default":"small","options":["small","large"]},
                {"key":"PUBLIC","label":"Public","field_type":"bool"}],
            "resources":[{"id":"rds","label":"RDS Database","icon":"mdi-database",
                          "description":"PostgreSQL","singleton":true,
                          "fields":[{"key":"DB_NAME","label":"Database","field_type":"string","required":true}],
                          "output_keys":["DB_HOST","DB_PORT"]},
                         {"id":"s3","label":"S3 Bucket"}],
            "mcp_tuning_fields":[{"key":"naming","label":"Naming convention",
                                  "placeholder":"{app}-{env}","default":"{app}"}],
            "min_deckwatch_version":"0.7.0"}"#,
    );
    assert_eq!(
        meta,
        json!({
            "name": "aws",
            "version": "0.8.0",
            "description": "AWS",
            "provides": ["aws:iam-role"],
            "depends_on": ["aws:credentials"],
            "optional_depends_on": ["dns:zone"],
            "config_schema": [
                {"key": "AWS_SECRET_ACCESS_KEY", "label": "Secret key", "description": "",
                 "field_type": "secret", "required": true, "options": [],
                 "env_source": "AWS_SECRET_ACCESS_KEY"},
                {"key": "SIZE", "label": "Size", "description": "Instance size",
                 "field_type": "select", "default": "small", "required": false,
                 "options": ["small", "large"]},
                {"key": "PUBLIC", "label": "Public", "description": "", "field_type": "bool",
                 "required": false, "options": []},
            ],
            "resources": [
                {"id": "rds", "label": "RDS Database", "icon": "mdi-database",
                 "description": "PostgreSQL", "singleton": true,
                 "fields": [{"key": "DB_NAME", "label": "Database", "description": "",
                             "field_type": "string", "required": true, "options": []}],
                 "output_keys": ["DB_HOST", "DB_PORT"]},
                {"id": "s3", "label": "S3 Bucket", "icon": "", "description": "",
                 "singleton": false, "fields": [], "output_keys": []},
            ],
            "mcp_tuning_fields": [
                {"key": "naming", "label": "Naming convention", "description": "",
                 "placeholder": "{app}-{env}", "default": "{app}"},
            ],
            "min_deckwatch_version": "0.7.0",
        })
    );
}

/// Events from the plugin event tests: the full shape, a partial event, and a
/// severity from a newer SDK.
#[test]
fn events_deckwatch_accepted_still_parse() {
    let (_, events) = read::<PluginResult>(
        r#"{"events":[
            {"severity":"error","code":"aws.assume_role_failed","message":"AccessDenied",
             "resource_id":"rds","object":{"api_version":"v1","kind":"ServiceAccount","name":"shop-sa"},
             "retryable":true,"hint":"Grant sts:AssumeRole"},
            {"message":"only a message"},
            {"severity":"critical"}]}"#,
    );
    assert_eq!(
        events,
        json!([
            {"severity": "error", "code": "aws.assume_role_failed", "message": "AccessDenied",
             "resource_id": "rds",
             "object": {"api_version": "v1", "kind": "ServiceAccount", "name": "shop-sa"},
             "retryable": true, "hint": "Grant sts:AssumeRole"},
            {"severity": "info", "code": "", "message": "only a message", "retryable": false},
            {"severity": "unknown", "code": "", "message": "", "retryable": false},
        ])
    );
}

/// One malformed event costs only itself.
#[test]
fn a_malformed_event_is_still_dropped_on_its_own() {
    let parsed = match parse_output::<PluginResult>(
        r#"{"env_vars":[{"name":"A","value":"1"}],
            "events":[{"severity":"warning","code":"fixture.ok","message":"fine"},
                      {"severity":"warning","code":"fixture.bad","message":42}]}"#,
    ) {
        Ok(parsed) => parsed,
        Err(e) => panic!("{e}"),
    };
    assert_eq!(parsed.result.env_vars.len(), 1);
    assert_eq!(
        parsed.events,
        [event(EventSeverity::Warning, "fixture.ok", "fine")]
    );
    assert_eq!(
        parsed.bad_events,
        ["events[1].message: invalid type: integer `42`, expected a string"]
    );
}

/// The exact JSON deckwatch-plugin-sdk pins for metadata with a skill
/// (`tests/wire_compat.rs`, `metadata_with_skills_json`, SDK v0.10.2):
/// deckwatch reads it as the SDK writes it, keeps the skill when the plugin
/// loads, and serves it with the digests of the bytes the plugin sent.
#[test]
fn metadata_with_skills_reads_as_the_sdk_pins_it() {
    const SKILL_MD: &str = "---\nname: vault-opt-in\ndescription: Opt in to Vault.\n---\n# Steps\n";
    let expected = json!({
        "name": "vault",
        "version": "",
        "description": "",
        "provides": [],
        "depends_on": [],
        "optional_depends_on": [],
        "config_schema": [],
        "resources": [],
        "mcp_tuning_fields": [],
        "skills": [{
            "name": "vault-opt-in",
            "files": [
                {"path": "SKILL.md", "content": SKILL_MD},
                {"path": "references/annotations.md", "content": "# Annotations\n"}
            ]
        }]
    });
    let (meta, _) = read::<PluginMetadata>(&expected.to_string());
    assert_eq!(meta, expected);

    let metadata: PluginMetadata = serde_json::from_value(meta).unwrap();
    let (kept, events) = crate::handlers::mcp_skills::check_plugin_skills(
        &metadata.name,
        metadata.skills.clone(),
        &SecretScrubber::default(),
    );
    assert!(events.is_empty(), "{events:?}");
    assert_eq!(kept, metadata.skills);

    let mut plugin = crate::plugin_fixture::FixturePlugin::new().loaded("vault");
    plugin.metadata = metadata;
    let registry = crate::handlers::mcp_skills::compose(&[plugin]);
    let entry = registry.get("vault-opt-in").expect("served").entry();
    assert_eq!(
        entry["resources"],
        json!([
            {"uri": "skill://vault-opt-in/SKILL.md",
             "digest": format!("sha256:{}", sha256_hex(SKILL_MD.as_bytes())),
             "size": SKILL_MD.len()},
            {"uri": "skill://vault-opt-in/references/annotations.md",
             "digest": format!("sha256:{}", sha256_hex(b"# Annotations\n")),
             "size": 14},
        ])
    );
}

/// `skills` are read one by one, like `events`: a malformed entry costs only
/// itself, never the rest of `metadata()` (the config schema, resources).
#[test]
fn a_malformed_skill_costs_only_itself() {
    let parsed = match parse_output::<PluginMetadata>(
        r#"{"name":"vault",
            "config_schema":[{"key":"VAULT_ADDR","label":"Address","field_type":"string"}],
            "skills":[
                {"name":"vault-a","files":[{"path":"SKILL.md","content":"x"}]},
                {"name":42},
                "not a skill",
                {"name":"vault-b","files":[{"path":"SKILL.md","content":7}]},
                {}
            ]}"#,
    ) {
        Ok(parsed) => parsed,
        Err(e) => panic!("{e}"),
    };
    assert_eq!(parsed.result.config_schema.len(), 1);
    let names: Vec<&str> = parsed
        .result
        .skills
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    // An empty entry parses (every key has a default); the load-time check
    // refuses it.
    assert_eq!(names, ["vault-a", ""]);
    assert_eq!(
        parsed.bad_skills,
        [
            "skills[1].name: invalid type: integer `42`, expected a string",
            "skills[2]: invalid type: string \"not a skill\", expected struct PluginSkill",
            "skills[3].files[0].content: invalid type: integer `7`, expected a string",
        ]
    );

    // Not an array: no skills, and the rest still loads.
    let parsed = parse_output::<PluginMetadata>(r#"{"name":"vault","skills":"all of them"}"#)
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(parsed.result.name, "vault");
    assert!(parsed.result.skills.is_empty());
    assert_eq!(parsed.bad_skills, ["skills: expected an array"]);

    // At most MAX_PLUGIN_ENTRIES are read.
    let max = crate::handlers::mcp_skills::MAX_PLUGIN_ENTRIES;
    let many: Vec<Value> = (0..max + 5)
        .map(|i| json!({"name": format!("vault-{i}")}))
        .collect();
    let raw = json!({"name": "vault", "skills": many}).to_string();
    let parsed = parse_output::<PluginMetadata>(&raw).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(parsed.result.skills.len(), max);
    assert_eq!(
        parsed.bad_skills,
        [format!(
            "skills: {} skills; only the first {max} are read",
            max + 5
        )]
    );

    // Only metadata has skills: other outputs ignore the key, as before.
    let parsed = parse_output::<PluginResult>(r#"{"skills":[{"name":42}]}"#)
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(parsed.bad_skills.is_empty());
}

// ── Output deckwatch refused ─────────────────────────────────────────────────

/// Required fields and types: what deckwatch refused, it still refuses, with
/// the same message.
#[test]
fn output_deckwatch_refused_is_still_refused() {
    assert_eq!(
        refused::<PluginResult>(r#"{"env_vars":[{"name":"A"},{"name":7}]}"#),
        "env_vars[1].name: invalid type: integer `7`, expected a string"
    );
    assert_eq!(
        refused::<PluginResult>(r#"{"env_vars":[{"value":"x"}]}"#),
        "env_vars[0]: missing field `name`"
    );
    assert_eq!(
        refused::<PluginResult>(
            r#"{"env_vars":[{"name":"A","value_from":{"secret_key_ref":{"name":"db"}}}]}"#
        ),
        "env_vars[0].value_from.secret_key_ref: missing field `key`"
    );
    assert_eq!(
        refused::<PluginResult>(
            r#"{"env_vars":[{"name":"A","value_from":{"config_map_key_ref":{"key":"host"}}}]}"#
        ),
        "env_vars[0].value_from.config_map_key_ref: missing field `name`"
    );
    assert_eq!(
        refused::<PluginResult>(r#"{"sidecars":[{"name":"redis"}]}"#),
        "sidecars[0]: missing field `image`"
    );
    assert_eq!(
        refused::<PluginResult>(
            r#"{"sidecars":[{"name":"r","image":"r","volumes":[{"name":"data"}]}]}"#
        ),
        "sidecars[0].volumes[0]: missing field `volume_type`"
    );
    assert_eq!(
        refused::<PluginResult>(
            r#"{"sidecars":[{"name":"r","image":"r","volume_mounts":[{"name":"data"}]}]}"#
        ),
        "sidecars[0].volume_mounts[0]: missing field `mount_path`"
    );
    assert_eq!(
        refused::<PluginResult>(r#"{"sidecars":[{"name":"r","image":"r","port":"80"}]}"#),
        "sidecars[0].port: invalid type: string \"80\", expected i32"
    );
    assert_eq!(
        refused::<PluginResult>(r#"{"wants_service_account":{"irsa_role_arn":"arn"}}"#),
        "wants_service_account: missing field `name`"
    );
    assert_eq!(
        refused::<PluginResult>(r#"{"kubernetes_resources":{}}"#),
        "kubernetes_resources: invalid type: map, expected a sequence"
    );
    // The one difference from deckwatch's copies: the message names the type
    // serde expected, and these three are the SDK's now (`EnvVarSourceSpec`,
    // `SecretKeyRefSpec` and `ConfigMapKeyRefSpec` before).
    assert_eq!(
        refused::<PluginResult>(r#"{"env_vars":[{"name":"A","value_from":"x"}]}"#),
        "env_vars[0].value_from: invalid type: string \"x\", expected struct EnvVarSource"
    );
    assert_eq!(
        refused::<PluginResult>(r#""done""#),
        "invalid type: string \"done\", expected struct PluginResult"
    );

    assert_eq!(refused::<PluginMetadata>("{}"), "missing field `name`");
    assert_eq!(
        refused::<PluginMetadata>(r#"{"name":"x","config_schema":[{"key":"A","label":"A"}]}"#),
        "config_schema[0]: missing field `field_type`"
    );
    assert_eq!(
        refused::<PluginMetadata>(r#"{"name":"x","resources":[{"id":"rds"}]}"#),
        "resources[0]: missing field `label`"
    );
    assert_eq!(
        refused::<PluginMetadata>(r#"{"name":"x","mcp_tuning_fields":[{"key":"k"}]}"#),
        "mcp_tuning_fields[0]: missing field `label`"
    );

    for status in ["Deleting", "available"] {
        assert_eq!(
            refused::<ResourceProvisionResult>(&format!(r#"{{"status":"{status}"}}"#)),
            format!(
                "status: unknown variant `{status}`, expected one of `Pending`, `Available`, `Failed`"
            )
        );
    }
    assert_eq!(
        refused::<ResourceProvisionResult>(r#"{"retry_after_secs":-1}"#),
        "retry_after_secs: invalid value: integer `-1`, expected u64"
    );

    assert_eq!(
        refused::<ResourceDeprovisionResult>(r#"{"delete_kubernetes_resources":[{"kind":7}]}"#),
        "delete_kubernetes_resources[0].kind: invalid type: integer `7`, expected a string"
    );
}

// ── What deckwatch writes ────────────────────────────────────────────────────

/// The input of `apply()`, `provision()` and `deprovision()`.
#[test]
fn plugin_input_is_unchanged() {
    let ctx = PluginContext {
        namespace: "shop".to_string(),
        deployment_name: "web".to_string(),
        annotations: map("myorg.io/vault", "enabled"),
        labels: map("app", "web"),
        plugin_outputs: HashMap::from([(
            "aws".to_string(),
            map("role_arn", "arn:aws:iam::123456789012:role/shop-web"),
        )]),
        provisioned_resources: HashMap::from([(
            "aws/rds".to_string(),
            map("DB_HOST", "shop.db.example.com"),
        )]),
        trace_context: Some(TRACEPARENT.to_string()),
    };
    assert_eq!(
        written(&ctx),
        concat!(
            r#"{"namespace":"shop","deployment_name":"web","annotations":{"myorg.io/vault":"enabled"},"#,
            r#""labels":{"app":"web"},"plugin_outputs":{"aws":{"role_arn":"arn:aws:iam::123456789012:role/shop-web"}},"#,
            r#""provisioned_resources":{"aws/rds":{"DB_HOST":"shop.db.example.com"}},"#,
            r#""trace_context":"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"}"#,
        )
    );
    assert_eq!(
        written(&PluginContext::default()),
        r#"{"namespace":"","deployment_name":"","annotations":{},"labels":{},"plugin_outputs":{},"provisioned_resources":{}}"#
    );

    let provision = ResourceProvisionRequest {
        application_name: "shop".to_string(),
        namespace: "shop-prod".to_string(),
        resource_id: "rds".to_string(),
        fields: map("instance_class", "db.t4g.micro"),
        trace_context: Some(TRACEPARENT.to_string()),
    };
    assert_eq!(
        written(&provision),
        concat!(
            r#"{"application_name":"shop","namespace":"shop-prod","resource_id":"rds","#,
            r#""fields":{"instance_class":"db.t4g.micro"},"#,
            r#""trace_context":"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"}"#,
        )
    );
    assert_eq!(
        written(&ResourceProvisionRequest::default()),
        r#"{"application_name":"","namespace":"","resource_id":"","fields":{}}"#
    );

    let deprovision = ResourceDeprovisionRequest {
        application_name: "shop".to_string(),
        namespace: "shop-prod".to_string(),
        resource_id: "rds".to_string(),
        state: map("DB_HOST", "shop.db.example.com"),
        fields: map("instance_class", "db.t4g.micro"),
        trace_context: Some(TRACEPARENT.to_string()),
    };
    assert_eq!(
        written(&deprovision),
        concat!(
            r#"{"application_name":"shop","namespace":"shop-prod","resource_id":"rds","#,
            r#""state":{"DB_HOST":"shop.db.example.com"},"fields":{"instance_class":"db.t4g.micro"},"#,
            r#""trace_context":"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"}"#,
        )
    );
    assert_eq!(
        written(&ResourceDeprovisionRequest::default()),
        r#"{"application_name":"","namespace":"","resource_id":"","state":{},"fields":{}}"#
    );
}

/// Sidecars, as stored with a provisioned resource (`sidecars`) and applied
/// to its application's workloads.
#[test]
fn stored_sidecars_are_unchanged() {
    let full = SidecarSpec {
        name: "redis".to_string(),
        image: "redis:7.4".to_string(),
        env: vec![
            EnvVarSpec {
                name: "MODE".to_string(),
                value: "cache".to_string(),
                value_from: None,
            },
            EnvVarSpec {
                name: "PASSWORD".to_string(),
                value: String::new(),
                value_from: Some(sdk::EnvVarSource {
                    secret_key_ref: Some(sdk::SecretKeyRef {
                        name: "redis".to_string(),
                        key: "password".to_string(),
                    }),
                    config_map_key_ref: None,
                }),
            },
            EnvVarSpec {
                name: "CONF".to_string(),
                value: String::new(),
                value_from: Some(sdk::EnvVarSource {
                    secret_key_ref: None,
                    config_map_key_ref: Some(sdk::ConfigMapKeyRef {
                        name: "redis".to_string(),
                        key: "conf".to_string(),
                    }),
                }),
            },
        ],
        port: Some(6379),
        cpu_request: Some("50m".to_string()),
        cpu_limit: Some("200m".to_string()),
        memory_request: Some("64Mi".to_string()),
        memory_limit: Some("128Mi".to_string()),
        cpu: Some("100m".to_string()),
        memory: Some("96Mi".to_string()),
        volumes: vec![
            VolumeSpec {
                name: "data".to_string(),
                volume_type: "emptyDir".to_string(),
                source_name: None,
                size_limit: Some("256Mi".to_string()),
            },
            VolumeSpec {
                name: "conf".to_string(),
                volume_type: "configMap".to_string(),
                source_name: Some("redis".to_string()),
                size_limit: None,
            },
        ],
        volume_mounts: vec![VolumeMountSpec {
            name: "data".to_string(),
            mount_path: "/data".to_string(),
            read_only: false,
            sub_path: None,
        }],
        primary_volume_mounts: vec![VolumeMountSpec {
            name: "conf".to_string(),
            mount_path: "/etc/redis".to_string(),
            read_only: true,
            sub_path: Some("redis.conf".to_string()),
        }],
    };
    assert_eq!(
        written(&full),
        concat!(
            r#"{"name":"redis","image":"redis:7.4","env":["#,
            r#"{"name":"MODE","value":"cache"},"#,
            r#"{"name":"PASSWORD","value_from":{"secret_key_ref":{"name":"redis","key":"password"}}},"#,
            r#"{"name":"CONF","value_from":{"config_map_key_ref":{"name":"redis","key":"conf"}}}],"#,
            r#""port":6379,"cpu_request":"50m","cpu_limit":"200m","memory_request":"64Mi","#,
            r#""memory_limit":"128Mi","cpu":"100m","memory":"96Mi","#,
            r#""volumes":[{"name":"data","volume_type":"emptyDir","size_limit":"256Mi"},"#,
            r#"{"name":"conf","volume_type":"configMap","source_name":"redis"}],"#,
            r#""volume_mounts":[{"name":"data","mount_path":"/data","read_only":false}],"#,
            r#""primary_volume_mounts":[{"name":"conf","mount_path":"/etc/redis","read_only":true,"sub_path":"redis.conf"}]}"#,
        )
    );
    assert_eq!(
        written(&sidecar("pgbouncer", "pgbouncer:1.23")),
        r#"{"name":"pgbouncer","image":"pgbouncer:1.23","env":[],"volumes":[],"volume_mounts":[],"primary_volume_mounts":[]}"#
    );
}

/// Events, as stored in the plugin status table and returned to API and MCP
/// clients.
#[test]
fn events_are_written_as_before() {
    let full = PluginEvent {
        severity: EventSeverity::Error,
        code: "aws.assume_role_failed".to_string(),
        message: "AccessDenied".to_string(),
        resource_id: Some("rds".to_string()),
        object: Some(object("v1", "ServiceAccount", "shop-sa")),
        retryable: true,
        hint: Some("Grant sts:AssumeRole".to_string()),
    };
    assert_eq!(
        written(&full),
        concat!(
            r#"{"severity":"error","code":"aws.assume_role_failed","message":"AccessDenied","#,
            r#""resource_id":"rds","object":{"api_version":"v1","kind":"ServiceAccount","name":"shop-sa"},"#,
            r#""retryable":true,"hint":"Grant sts:AssumeRole"}"#,
        )
    );
    assert_eq!(
        written(&PluginEvent::default()),
        r#"{"severity":"info","code":"","message":"","retryable":false}"#
    );
    assert_eq!(
        written(&KubernetesObjectRef::default()),
        r#"{"api_version":"","kind":"","name":""}"#
    );
    assert_eq!(full.legacy_text(), "aws.assume_role_failed: AccessDenied");
    assert_eq!(
        event(EventSeverity::Warning, "", "no code").legacy_text(),
        "no code"
    );
}

/// The schema `GET /api/plugins` serves: config fields, resources and MCP
/// tuning fields.
#[test]
fn served_plugin_schema_is_unchanged() {
    let field = ConfigField {
        key: "AWS_REGION".to_string(),
        label: "AWS Region".to_string(),
        description: "The AWS region".to_string(),
        field_type: ConfigFieldType::Select,
        default: Some("us-east-1".to_string()),
        required: true,
        options: vec!["us-east-1".to_string(), "eu-west-1".to_string()],
        env_source: Some("AWS_REGION".to_string()),
    };
    assert_eq!(
        written(&field),
        concat!(
            r#"{"key":"AWS_REGION","label":"AWS Region","description":"The AWS region","#,
            r#""field_type":"select","default":"us-east-1","required":true,"#,
            r#""options":["us-east-1","eu-west-1"],"env_source":"AWS_REGION"}"#,
        )
    );
    assert_eq!(
        written(&ConfigField::default()),
        r#"{"key":"","label":"","description":"","field_type":"string","required":false,"options":[]}"#
    );

    let resource = PluginResource {
        id: "rds".to_string(),
        label: "RDS Database".to_string(),
        icon: "mdi-database".to_string(),
        description: "PostgreSQL".to_string(),
        singleton: true,
        fields: vec![config_field("DB_NAME", ConfigFieldType::String)],
        output_keys: vec!["DB_HOST".to_string(), "DB_PORT".to_string()],
    };
    assert_eq!(
        written(&resource),
        concat!(
            r#"{"id":"rds","label":"RDS Database","icon":"mdi-database","description":"PostgreSQL","#,
            r#""singleton":true,"fields":[{"key":"DB_NAME","label":"DB_NAME","description":"","#,
            r#""field_type":"string","required":false,"options":[]}],"output_keys":["DB_HOST","DB_PORT"]}"#,
        )
    );
    assert_eq!(
        written(&PluginResource::default()),
        r#"{"id":"","label":"","icon":"","description":"","singleton":false,"fields":[],"output_keys":[]}"#
    );

    let tuning = McpTuningField {
        key: "naming".to_string(),
        label: "Naming convention".to_string(),
        description: "How resources are named".to_string(),
        placeholder: "{app}-{env}".to_string(),
        default: Some("{app}".to_string()),
    };
    assert_eq!(
        written(&tuning),
        r#"{"key":"naming","label":"Naming convention","description":"How resources are named","placeholder":"{app}-{env}","default":"{app}"}"#
    );
    assert_eq!(
        written(&McpTuningField::default()),
        r#"{"key":"","label":"","description":"","placeholder":""}"#
    );
}

#[test]
fn enums_are_written_as_before() {
    for (field_type, json) in [
        (ConfigFieldType::String, "string"),
        (ConfigFieldType::Secret, "secret"),
        (ConfigFieldType::Bool, "bool"),
        (ConfigFieldType::KeyValue, "key_value"),
        (ConfigFieldType::Select, "select"),
        (ConfigFieldType::Unknown, "unknown"),
    ] {
        assert_eq!(written(&field_type), format!("\"{json}\""));
    }
    assert_eq!(ConfigFieldType::default(), ConfigFieldType::String);

    for (severity, json) in [
        (EventSeverity::Info, "info"),
        (EventSeverity::Warning, "warning"),
        (EventSeverity::Error, "error"),
        (EventSeverity::Unknown, "unknown"),
    ] {
        assert_eq!(written(&severity), format!("\"{json}\""));
    }
    assert_eq!(EventSeverity::default(), EventSeverity::Info);

    for (status, json) in [
        (ProvisioningStatus::Pending, "Pending"),
        (ProvisioningStatus::Available, "Available"),
        (ProvisioningStatus::Failed, "Failed"),
    ] {
        assert_eq!(written(&status), format!("\"{json}\""));
    }
    assert_eq!(ProvisioningStatus::default(), ProvisioningStatus::Pending);
}

#[test]
fn provision_results_and_service_account_requests_are_written_as_before() {
    let result = ResourceProvisionResult {
        state: map("DB_HOST", "shop.db.example.com"),
        deployment_annotations: map("deckwatch.io/aws-rds", "shop"),
        sidecars: vec![sidecar("pgbouncer", "pgbouncer:1.23")],
        init_containers: vec![sidecar("migrate", "migrate:4")],
        kubernetes_resources: vec![json!({
            "apiVersion": "v1",
            "kind": "ServiceAccount",
            "metadata": {"name": "shop-sa", "namespace": "shop"},
        })],
        wants_service_accounts: vec![WantsServiceAccount {
            name: "shop-db-bootstrap".to_string(),
            irsa_role_arn: "arn:aws:iam::123456789012:role/shop-bootstrap".to_string(),
        }],
        errors: vec!["tag missing".to_string()],
        warnings: vec!["still creating".to_string()],
        status: ProvisioningStatus::Available,
        retry_after_secs: Some(30),
        events: vec![event(EventSeverity::Warning, "aws.slow", "still creating")],
    };
    assert_eq!(
        written(&result),
        concat!(
            r#"{"state":{"DB_HOST":"shop.db.example.com"},"deployment_annotations":{"deckwatch.io/aws-rds":"shop"},"#,
            r#""sidecars":[{"name":"pgbouncer","image":"pgbouncer:1.23","env":[],"volumes":[],"volume_mounts":[],"primary_volume_mounts":[]}],"#,
            r#""init_containers":[{"name":"migrate","image":"migrate:4","env":[],"volumes":[],"volume_mounts":[],"primary_volume_mounts":[]}],"#,
            r#""kubernetes_resources":[{"apiVersion":"v1","kind":"ServiceAccount","metadata":{"name":"shop-sa","namespace":"shop"}}],"#,
            r#""wants_service_accounts":[{"name":"shop-db-bootstrap","irsa_role_arn":"arn:aws:iam::123456789012:role/shop-bootstrap"}],"#,
            r#""errors":["tag missing"],"warnings":["still creating"],"status":"Available","retry_after_secs":30,"#,
            r#""events":[{"severity":"warning","code":"aws.slow","message":"still creating","retryable":false}]}"#,
        )
    );
    assert_eq!(
        written(&ResourceProvisionResult::default()),
        r#"{"state":{},"deployment_annotations":{},"sidecars":[],"kubernetes_resources":[],"errors":[],"status":"Pending"}"#
    );

    let wanted = WantsServiceAccount {
        name: "shop-sa".to_string(),
        irsa_role_arn: "arn:aws:iam::123456789012:role/shop".to_string(),
    };
    assert_eq!(
        written(&wanted),
        r#"{"name":"shop-sa","irsa_role_arn":"arn:aws:iam::123456789012:role/shop"}"#
    );
}

/// deckwatch only reads these three, so the order of their keys doesn't
/// matter: a populated one has the same keys and values as before, and an
/// empty one the same bytes.
#[test]
fn plugin_output_types_have_the_same_fields() {
    let result = PluginResult {
        env_vars: vec![EnvVarSpec {
            name: "VAULT_ADDR".to_string(),
            value: "https://vault.example.com:8200".to_string(),
            value_from: None,
        }],
        sidecars: vec![sidecar("vault-agent", "vault:1.18")],
        kubernetes_resources: vec![json!({"apiVersion": "v1", "kind": "ConfigMap"})],
        service_account_name: Some("vault".to_string()),
        wants_service_account: Some(WantsServiceAccount {
            name: "vault".to_string(),
            irsa_role_arn: String::new(),
        }),
        outputs: map("vault_role", "shop"),
        deployment_annotations: map("myorg.io/vault-injected", "true"),
        deployment_labels: map("myorg.io/managed-by-vault", "true"),
        init_containers: vec![sidecar("vault-init", "vault:1.18")],
        errors: vec!["vault.token_missing: No Vault token".to_string()],
        warnings: vec!["vault.addr_default: VAULT_ADDR is not set".to_string()],
        events: vec![event(
            EventSeverity::Error,
            "vault.token_missing",
            "No Vault token",
        )],
    };
    assert_eq!(
        serde_json::to_value(&result).unwrap(),
        json!({
            "env_vars": [{"name": "VAULT_ADDR", "value": "https://vault.example.com:8200"}],
            "sidecars": [{"name": "vault-agent", "image": "vault:1.18", "env": [],
                          "volumes": [], "volume_mounts": [], "primary_volume_mounts": []}],
            "kubernetes_resources": [{"apiVersion": "v1", "kind": "ConfigMap"}],
            "service_account_name": "vault",
            "wants_service_account": {"name": "vault", "irsa_role_arn": ""},
            "outputs": {"vault_role": "shop"},
            "deployment_annotations": {"myorg.io/vault-injected": "true"},
            "deployment_labels": {"myorg.io/managed-by-vault": "true"},
            "init_containers": [{"name": "vault-init", "image": "vault:1.18", "env": [],
                                 "volumes": [], "volume_mounts": [], "primary_volume_mounts": []}],
            "errors": ["vault.token_missing: No Vault token"],
            "warnings": ["vault.addr_default: VAULT_ADDR is not set"],
            "events": [{"severity": "error", "code": "vault.token_missing",
                        "message": "No Vault token", "retryable": false}],
        })
    );
    assert_eq!(
        written(&PluginResult::default()),
        r#"{"env_vars":[],"sidecars":[],"kubernetes_resources":[],"outputs":{},"deployment_annotations":{},"deployment_labels":{}}"#
    );

    let metadata = PluginMetadata {
        name: "aws".to_string(),
        version: "0.8.0".to_string(),
        description: "AWS".to_string(),
        provides: vec!["aws:iam-role".to_string()],
        depends_on: vec!["aws:credentials".to_string()],
        optional_depends_on: vec!["dns:zone".to_string()],
        config_schema: vec![config_field("AWS_REGION", ConfigFieldType::String)],
        resources: vec![PluginResource {
            id: "s3".to_string(),
            label: "S3 Bucket".to_string(),
            ..Default::default()
        }],
        min_deckwatch_version: Some("0.7.0".to_string()),
        mcp_tuning_fields: vec![McpTuningField {
            key: "naming".to_string(),
            label: "Naming".to_string(),
            ..Default::default()
        }],
        skills: vec![sdk::PluginSkill {
            name: "aws-provision-s3".to_string(),
            files: vec![sdk::SkillFile {
                path: "SKILL.md".to_string(),
                content: "# Provision S3".to_string(),
            }],
        }],
    };
    assert_eq!(
        serde_json::to_value(&metadata).unwrap(),
        json!({
            "name": "aws",
            "version": "0.8.0",
            "description": "AWS",
            "provides": ["aws:iam-role"],
            "depends_on": ["aws:credentials"],
            "optional_depends_on": ["dns:zone"],
            "config_schema": [{"key": "AWS_REGION", "label": "AWS_REGION", "description": "",
                               "field_type": "string", "required": false, "options": []}],
            "resources": [{"id": "s3", "label": "S3 Bucket", "icon": "", "description": "",
                           "singleton": false, "fields": [], "output_keys": []}],
            "min_deckwatch_version": "0.7.0",
            "mcp_tuning_fields": [{"key": "naming", "label": "Naming", "description": "",
                                   "placeholder": ""}],
            "skills": [{"name": "aws-provision-s3",
                        "files": [{"path": "SKILL.md", "content": "# Provision S3"}]}],
        })
    );
    assert_eq!(
        written(&PluginMetadata::default()),
        r#"{"name":"","version":"","description":"","provides":[],"depends_on":[],"optional_depends_on":[],"config_schema":[],"resources":[],"mcp_tuning_fields":[]}"#
    );

    let deprovision = ResourceDeprovisionResult {
        errors: vec!["could not delete the IAM role".to_string()],
        message: "Bucket kept".to_string(),
        events: vec![event(EventSeverity::Info, "aws.bucket_kept", "Bucket kept")],
        delete_kubernetes_resources: vec![
            object("batch/v1", "Job", "shop-db-bootstrap"),
            object("v1", "ServiceAccount", "shop-sa"),
        ],
    };
    assert_eq!(
        serde_json::to_value(&deprovision).unwrap(),
        json!({
            "errors": ["could not delete the IAM role"],
            "message": "Bucket kept",
            "events": [{"severity": "info", "code": "aws.bucket_kept", "message": "Bucket kept",
                        "retryable": false}],
            "delete_kubernetes_resources": [
                {"api_version": "batch/v1", "kind": "Job", "name": "shop-db-bootstrap"},
                {"api_version": "v1", "kind": "ServiceAccount", "name": "shop-sa"},
            ],
        })
    );
    assert_eq!(
        written(&ResourceDeprovisionResult::default()),
        r#"{"errors":[],"message":""}"#
    );
}

// ── Settings ─────────────────────────────────────────────────────────────────

/// A `key_value` setting is checked with the SDK's `parse_key_value_field`,
/// which plugins read it with, and the errors are the ones deckwatch's own
/// check returned.
#[test]
fn key_value_settings_are_checked_as_before() {
    for ok in ["", "  ", "{}", r#"{"Team":"platform","CostCenter":"1234"}"#] {
        assert_eq!(validate_key_value_field(ok), Ok(()), "{ok:?}");
    }
    assert_eq!(
        validate_key_value_field(r#"["Team"]"#),
        Err("expected a JSON object of string keys to string values".to_string())
    );
    // The first non-string value in key order.
    assert_eq!(
        validate_key_value_field(r#"{"Team":"platform","b":1,"a":{"x":"y"}}"#),
        Err(r#"value for "a" must be a string, got {"x":"y"}"#.to_string())
    );
    let err = validate_key_value_field("Team=platform").unwrap_err();
    assert!(err.starts_with("not a JSON object: "), "{err}");
}
