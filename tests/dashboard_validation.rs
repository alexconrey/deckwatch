use std::collections::HashSet;
use std::fs;

fn load_dashboard(name: &str) -> serde_json::Value {
    let path = format!("dashboards/{name}");
    let content = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    serde_json::from_str(&content).unwrap_or_else(|e| panic!("parse {path}: {e}"))
}

fn validate_dashboard(name: &str) {
    let dash = load_dashboard(name);

    assert!(dash["title"].is_string(), "{name}: missing title");
    assert!(dash["uid"].is_string(), "{name}: missing uid");
    assert!(dash["panels"].is_array(), "{name}: missing panels array");

    let panels = dash["panels"].as_array().unwrap();
    assert!(!panels.is_empty(), "{name}: no panels defined");

    let mut ids = HashSet::new();
    for panel in panels {
        let id = panel["id"]
            .as_u64()
            .unwrap_or_else(|| panic!("{name}: panel missing numeric id: {panel}"));
        assert!(ids.insert(id), "{name}: duplicate panel id {id}");

        assert!(panel["type"].is_string(), "{name}: panel {id} missing type");

        if panel["type"].as_str() == Some("row") {
            continue;
        }

        assert!(
            panel["gridPos"].is_object(),
            "{name}: panel {id} missing gridPos"
        );

        let targets = panel.get("targets");
        assert!(
            targets.is_some() && targets.unwrap().is_array(),
            "{name}: panel {id} ({}) missing targets array",
            panel["title"].as_str().unwrap_or("untitled")
        );

        let targets = targets.unwrap().as_array().unwrap();
        assert!(
            !targets.is_empty(),
            "{name}: panel {id} ({}) has empty targets",
            panel["title"].as_str().unwrap_or("untitled")
        );

        for target in targets {
            assert!(
                target["expr"].is_string(),
                "{name}: panel {id} target missing expr"
            );
            let expr = target["expr"].as_str().unwrap();
            assert!(!expr.is_empty(), "{name}: panel {id} target has empty expr");
        }
    }

    let templating = &dash["templating"]["list"];
    assert!(templating.is_array(), "{name}: missing templating.list");

    let vars = templating.as_array().unwrap();
    let has_datasource = vars
        .iter()
        .any(|v| v["name"].as_str() == Some("datasource"));
    assert!(
        has_datasource,
        "{name}: missing datasource template variable"
    );

    assert!(
        dash["schemaVersion"].is_u64(),
        "{name}: missing schemaVersion"
    );
}

#[test]
fn dashboard_overview_is_valid() {
    validate_dashboard("deckwatch-overview.json");
}

#[test]
fn dashboard_mcp_is_valid() {
    validate_dashboard("deckwatch-mcp.json");
}

#[test]
fn dashboard_infrastructure_is_valid() {
    validate_dashboard("deckwatch-infrastructure.json");
}

#[test]
fn dashboard_infrastructure_has_plugin_panels() {
    let dash = load_dashboard("deckwatch-infrastructure.json");
    let panels = dash["panels"].as_array().unwrap();

    let has_plugins_row = panels
        .iter()
        .any(|p| p["type"].as_str() == Some("row") && p["title"].as_str() == Some("Plugins"));
    assert!(
        has_plugins_row,
        "infrastructure dashboard must have a Plugins row"
    );

    let plugin_metric_panels: Vec<_> = panels
        .iter()
        .filter(|p| {
            p["type"].as_str() != Some("row")
                && p.get("targets")
                    .and_then(|t| t.as_array())
                    .map(|targets| {
                        targets.iter().any(|t| {
                            t["expr"]
                                .as_str()
                                .map(|e| e.contains("deckwatch_plugin"))
                                .unwrap_or(false)
                        })
                    })
                    .unwrap_or(false)
        })
        .collect();

    assert!(
        plugin_metric_panels.len() >= 6,
        "expected at least 6 plugin metric panels, found {}",
        plugin_metric_panels.len()
    );
}

#[test]
fn dashboard_infrastructure_has_psi_panels() {
    let dash = load_dashboard("deckwatch-infrastructure.json");
    let panels = dash["panels"].as_array().unwrap();

    let psi_panels: Vec<_> = panels
        .iter()
        .filter(|p| {
            p.get("targets")
                .and_then(|t| t.as_array())
                .map(|targets| {
                    targets.iter().any(|t| {
                        t["expr"]
                            .as_str()
                            .map(|e| e.contains("container_pressure"))
                            .unwrap_or(false)
                    })
                })
                .unwrap_or(false)
        })
        .collect();

    assert_eq!(
        psi_panels.len(),
        3,
        "expected 3 PSI pressure panels (CPU, Memory, I/O), found {}",
        psi_panels.len()
    );
}

#[test]
fn all_dashboards_cross_link_via_tag() {
    for name in &[
        "deckwatch-overview.json",
        "deckwatch-mcp.json",
        "deckwatch-infrastructure.json",
    ] {
        let dash = load_dashboard(name);
        let tags = dash["tags"]
            .as_array()
            .unwrap_or_else(|| panic!("{name}: missing tags"));
        let has_deckwatch_tag = tags.iter().any(|t| t.as_str() == Some("deckwatch"));
        assert!(
            has_deckwatch_tag,
            "{name}: missing 'deckwatch' tag for cross-linking"
        );
    }
}

// ---------------------------------------------------------------------------
// MCP panels on the OTLP histogram, gauges counted once
// ---------------------------------------------------------------------------

const DASHBOARDS: [&str; 3] = [
    "deckwatch-overview.json",
    "deckwatch-mcp.json",
    "deckwatch-infrastructure.json",
];

/// mcp-k8s's `mcp.server.operation.duration`, through Prometheus's OTLP
/// receiver (`UnderscoreEscapingWithSuffixes`).
const OTLP_HISTOGRAM: &str = "mcp_server_operation_duration_seconds";

/// Every query target of `name`, with its panel's title.
fn targets(name: &str) -> Vec<(String, serde_json::Value)> {
    fn walk(panels: &[serde_json::Value], out: &mut Vec<(String, serde_json::Value)>) {
        for panel in panels {
            let title = panel["title"].as_str().unwrap_or("untitled").to_string();
            for target in panel["targets"].as_array().into_iter().flatten() {
                out.push((title.clone(), target.clone()));
            }
            if let Some(nested) = panel["panels"].as_array() {
                walk(nested, out);
            }
        }
    }
    let dash = load_dashboard(name);
    let mut out = Vec::new();
    walk(dash["panels"].as_array().unwrap(), &mut out);
    out
}

fn expr(target: &serde_json::Value) -> &str {
    target["expr"].as_str().unwrap_or_default()
}

#[test]
fn mcp_panels_read_the_otlp_histogram_of_deckwatchs_job() {
    for name in ["deckwatch-mcp.json", "deckwatch-overview.json"] {
        let dash = load_dashboard(name);
        let job = dash["templating"]["list"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == "job")
            .unwrap_or_else(|| panic!("{name}: no job variable"));
        assert_eq!(
            job["query"]["query"],
            format!("label_values({OTLP_HISTOGRAM}_count, job)"),
            "{name}"
        );
        assert_eq!(job["current"]["value"], "deckwatch", "{name}");
        assert_eq!(
            job["includeAll"], false,
            "{name}: All would mix other jobs in"
        );

        let mut otlp = 0;
        for (title, target) in targets(name) {
            let e = expr(&target);
            // deckwatch's own /metrics MCP series and the OTLP histogram
            // count the same calls: never both.
            assert!(!e.contains("deckwatch_mcp_"), "{name}: {title}: {e}");
            if !e.contains(OTLP_HISTOGRAM) {
                continue;
            }
            otlp += 1;
            assert!(e.contains(r#"job=~"$job""#), "{name}: {title}: {e}");
            // deckwatch exports every 60 s by default, and $__rate_interval
            // is at least four min steps.
            assert_eq!(target["interval"], "1m", "{name}: {title}");
        }
        assert!(otlp >= 4, "{name}: only {otlp} queries on {OTLP_HISTOGRAM}");
    }
    for (title, target) in targets("deckwatch-mcp.json") {
        assert!(
            expr(&target).contains(OTLP_HISTOGRAM),
            "deckwatch-mcp.json: {title} doesn't read {OTLP_HISTOGRAM}"
        );
    }
}

#[test]
fn rates_use_the_rate_interval_and_counts_the_time_range() {
    for name in DASHBOARDS {
        for (title, target) in targets(name) {
            let e = expr(&target);
            for range in e.split('[').skip(1).filter_map(|s| s.split(']').next()) {
                match range {
                    "$__rate_interval" => {}
                    // increase() over the dashboard's time range, for the
                    // tables and the pie chart.
                    "$__range" => assert_eq!(
                        target["instant"], true,
                        "{name}: {title}: $__range in a range query"
                    ),
                    other => panic!("{name}: {title}: range [{other}] in {e}"),
                }
            }
        }
    }
}

#[test]
fn denied_panels_count_guardrail_denials() {
    let mut denied_panels = 0;
    for name in DASHBOARDS {
        for (title, target) in targets(name) {
            if title.contains("Denied") || title.contains("Denials") {
                denied_panels += 1;
                assert!(
                    expr(&target).contains(r#"mcp_k8s_decision="denied""#),
                    "{name}: {title}: {}",
                    expr(&target)
                );
            }
        }
    }
    assert_eq!(
        denied_panels, 4,
        "Denied Tool Calls, Denied Calls by Tool, Top Denied Tools, MCP Tool Denials/s"
    );
}

/// Gauges every replica exports with the same value: aggregated with `max`
/// (directly, or `max by (...)`), so N replicas don't count them N times.
#[test]
fn cluster_wide_gauges_are_counted_once() {
    const GAUGES: [&str; 4] = [
        "deckwatch_deployments_managed_total",
        "deckwatch_ingresses_managed_total",
        "deckwatch_gitops_watchers_total",
        "deckwatch_plugins_loaded",
    ];
    let mut seen = 0;
    for name in DASHBOARDS {
        for (title, target) in targets(name) {
            let e = expr(&target);
            for gauge in GAUGES {
                for (i, _) in e.match_indices(gauge) {
                    seen += 1;
                    let before = &e[..i];
                    let wrapped = before.rfind("max").is_some_and(|m| {
                        let rest = &before[m + 3..];
                        rest == "("
                            || rest
                                .strip_prefix(" by (")
                                .and_then(|r| r.strip_suffix(") ("))
                                .is_some_and(|labels| !labels.contains(['(', ')']))
                    });
                    assert!(
                        wrapped,
                        "{name}: {title}: {gauge} isn't taken with max: {e}"
                    );
                }
            }
        }
    }
    assert!(seen >= 8, "only {seen} gauge queries found");
}
