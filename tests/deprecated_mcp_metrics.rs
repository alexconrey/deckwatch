//! mcp-k8s 0.7 deprecated its Prometheus metrics, and 0.8 removes them:
//! `mcp_k8s_tool_calls_total`, `mcp_k8s_tool_call_duration_seconds` (and its
//! `_bucket`, `_sum` and `_count` series) and `mcp_requests_total`. The
//! OpenTelemetry histogram `mcp.server.operation.duration`, which deckwatch
//! exports over OTLP (`mcp_server_operation_duration_seconds` in Prometheus),
//! carries the same data. Nothing in deckwatch's code, UI or bundled
//! dashboards may read the old names again.

use std::fs;
use std::path::{Path, PathBuf};

/// The deprecated names. A match must start a metric name: deckwatch's own
/// `deckwatch_mcp_requests_total` isn't `mcp_requests_total`.
const DEPRECATED: &[&str] = &[
    "mcp_k8s_tool_calls_total",
    "mcp_k8s_tool_call_duration_seconds",
    "mcp_requests_total",
];

/// Where they must not appear, relative to the repository root.
const SCANNED: &[&str] = &["src", "frontend/src", "dashboards"];

/// The byte offsets where one of [`DEPRECATED`] starts a name in `text`,
/// with the name found.
fn deprecated_names(text: &[u8]) -> Vec<(usize, &'static str)> {
    let in_name = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut found = Vec::new();
    for name in DEPRECATED {
        let name_bytes = name.as_bytes();
        for (i, window) in text.windows(name_bytes.len()).enumerate() {
            if window == name_bytes && (i == 0 || !in_name(text[i - 1])) {
                found.push((i, *name));
            }
        }
    }
    found.sort();
    found
}

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display()));
    for entry in entries {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            files(&path, out);
        } else {
            out.push(path);
        }
    }
}

#[test]
fn the_check_matches_whole_metric_names() {
    let hits = |s: &str| {
        deprecated_names(s.as_bytes())
            .into_iter()
            .map(|(_, name)| name)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        hits("sum(rate(mcp_requests_total[5m]))"),
        ["mcp_requests_total"]
    );
    assert_eq!(
        hits("rate(mcp_k8s_tool_call_duration_seconds_bucket[5m])"),
        ["mcp_k8s_tool_call_duration_seconds"]
    );
    assert_eq!(
        hits("mcp_k8s_tool_calls_total{status=\"denied\"}"),
        ["mcp_k8s_tool_calls_total"]
    );
    assert!(hits("deckwatch_mcp_requests_total{method=\"ping\"}").is_empty());
    assert!(hits("mcp_server_operation_duration_seconds_count").is_empty());
}

#[test]
fn no_deprecated_mcp_k8s_metric_is_read() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut problems = Vec::new();
    for dir in SCANNED {
        let mut paths = Vec::new();
        files(&root.join(dir), &mut paths);
        assert!(!paths.is_empty(), "{dir}: no files to check");
        for path in paths {
            let text = fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            for (offset, name) in deprecated_names(&text) {
                let line = 1 + text[..offset].iter().filter(|b| **b == b'\n').count();
                let shown = path.strip_prefix(root).unwrap_or(&path).display();
                problems.push(format!("{shown}:{line}: {name}"));
            }
        }
    }
    assert!(
        problems.is_empty(),
        "mcp-k8s's deprecated Prometheus metrics are gone in mcp-k8s 0.8; read the \
         OpenTelemetry histogram mcp_server_operation_duration_seconds instead:\n{}",
        problems.join("\n")
    );
}
