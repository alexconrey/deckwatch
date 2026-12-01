// Unit tests for the pure helpers in src/handlers/deployments.rs
// (build_probe, build_resources, resolve_ports, the annotation helpers).

use super::*;
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;

// ---- build_probe ----

#[test]
fn build_probe_http_get_uses_provided_port_and_path() {
    let input = ProbeInput {
        probe_type: "httpGet".to_string(),
        path: Some("/healthz".to_string()),
        port: Some(8080),
        command: None,
        initial_delay_seconds: Some(5),
        period_seconds: Some(10),
        timeout_seconds: Some(2),
        failure_threshold: Some(3),
        success_threshold: Some(1),
    };
    let probe = build_probe(input);
    let http = probe.http_get.expect("httpGet action present");
    assert_eq!(http.path.as_deref(), Some("/healthz"));
    assert!(matches!(http.port, IntOrString::Int(8080)));
    assert_eq!(probe.initial_delay_seconds, Some(5));
    assert_eq!(probe.period_seconds, Some(10));
    assert_eq!(probe.timeout_seconds, Some(2));
    assert_eq!(probe.failure_threshold, Some(3));
    assert_eq!(probe.success_threshold, Some(1));
    assert!(probe.tcp_socket.is_none());
    assert!(probe.exec.is_none());
}

#[test]
fn build_probe_http_get_defaults_port_to_80_when_omitted() {
    let input = ProbeInput {
        probe_type: "httpGet".to_string(),
        path: Some("/".to_string()),
        port: None,
        command: None,
        initial_delay_seconds: None,
        period_seconds: None,
        timeout_seconds: None,
        failure_threshold: None,
        success_threshold: None,
    };
    let probe = build_probe(input);
    let http = probe.http_get.unwrap();
    assert!(matches!(http.port, IntOrString::Int(80)));
}

#[test]
fn build_probe_tcp_socket_variant() {
    let input = ProbeInput {
        probe_type: "tcpSocket".to_string(),
        path: None,
        port: Some(9090),
        command: None,
        initial_delay_seconds: None,
        period_seconds: None,
        timeout_seconds: None,
        failure_threshold: None,
        success_threshold: None,
    };
    let probe = build_probe(input);
    assert!(probe.http_get.is_none());
    let tcp = probe.tcp_socket.expect("tcpSocket action present");
    assert!(matches!(tcp.port, IntOrString::Int(9090)));
}

#[test]
fn build_probe_exec_variant() {
    let input = ProbeInput {
        probe_type: "exec".to_string(),
        path: None,
        port: None,
        command: Some(vec!["cat".to_string(), "/tmp/ready".to_string()]),
        initial_delay_seconds: None,
        period_seconds: None,
        timeout_seconds: None,
        failure_threshold: None,
        success_threshold: None,
    };
    let probe = build_probe(input);
    assert!(probe.http_get.is_none());
    assert!(probe.tcp_socket.is_none());
    let exec = probe.exec.expect("exec action present");
    assert_eq!(
        exec.command.as_deref(),
        Some(&["cat".to_string(), "/tmp/ready".to_string()][..])
    );
}

#[test]
fn build_probe_unknown_type_yields_empty_probe() {
    let input = ProbeInput {
        probe_type: "gibberish".to_string(),
        path: None,
        port: None,
        command: None,
        initial_delay_seconds: Some(1),
        period_seconds: None,
        timeout_seconds: None,
        failure_threshold: None,
        success_threshold: None,
    };
    let probe = build_probe(input);
    assert!(probe.http_get.is_none());
    assert!(probe.tcp_socket.is_none());
    assert!(probe.exec.is_none());
    // Numeric fields still flow through even for unknown types.
    assert_eq!(probe.initial_delay_seconds, Some(1));
}

// ---- build_resources ----

#[test]
fn build_resources_returns_none_when_both_missing() {
    assert!(build_resources(None, None).is_none());
}

#[test]
fn build_resources_only_requests() {
    let r = build_resources(
        Some(ResourceSpec {
            cpu: Some("100m".to_string()),
            memory: Some("128Mi".to_string()),
        }),
        None,
    )
    .unwrap();
    let requests = r.requests.unwrap();
    assert_eq!(requests.get("cpu").unwrap().0, "100m");
    assert_eq!(requests.get("memory").unwrap().0, "128Mi");
    assert!(r.limits.is_none());
}

#[test]
fn build_resources_only_limits() {
    let r = build_resources(
        None,
        Some(ResourceSpec {
            cpu: Some("500m".to_string()),
            memory: None,
        }),
    )
    .unwrap();
    let limits = r.limits.unwrap();
    assert_eq!(limits.get("cpu").unwrap().0, "500m");
    assert!(!limits.contains_key("memory"));
    assert!(r.requests.is_none());
}

#[test]
fn build_resources_both() {
    let r = build_resources(
        Some(ResourceSpec {
            cpu: Some("100m".to_string()),
            memory: Some("128Mi".to_string()),
        }),
        Some(ResourceSpec {
            cpu: Some("500m".to_string()),
            memory: Some("512Mi".to_string()),
        }),
    )
    .unwrap();
    assert_eq!(r.requests.as_ref().unwrap().get("cpu").unwrap().0, "100m");
    assert_eq!(r.limits.as_ref().unwrap().get("cpu").unwrap().0, "500m");
}

// ---- resolve_ports ----

#[test]
fn resolve_ports_returns_none_when_both_inputs_missing() {
    assert!(resolve_ports(None, None).is_none());
}

#[test]
fn resolve_ports_legacy_single_port_is_wrapped_into_one_entry() {
    let ports = resolve_ports(Some(8080), None).expect("some ports");
    assert_eq!(ports.len(), 1);
    assert_eq!(ports[0].container_port, 8080);
    assert!(ports[0].name.is_none());
    assert!(ports[0].protocol.is_none());
}

#[test]
fn resolve_ports_new_array_wins_over_legacy_field() {
    let list = vec![
        PortInput {
            port: 9000,
            name: Some("api".to_string()),
            protocol: Some("tcp".to_string()),
        },
        PortInput {
            port: 9001,
            name: Some("metrics".to_string()),
            protocol: Some("TCP".to_string()),
        },
    ];
    // Legacy `port` is 80 but should be ignored because `ports` is set.
    let ports = resolve_ports(Some(80), Some(list)).expect("some ports");
    assert_eq!(ports.len(), 2);
    assert_eq!(ports[0].container_port, 9000);
    assert_eq!(ports[0].name.as_deref(), Some("api"));
    // Protocol was `"tcp"` — must be normalized to uppercase for k8s.
    assert_eq!(ports[0].protocol.as_deref(), Some("TCP"));
    assert_eq!(ports[1].container_port, 9001);
    assert_eq!(ports[1].name.as_deref(), Some("metrics"));
    assert_eq!(ports[1].protocol.as_deref(), Some("TCP"));
}

#[test]
fn resolve_ports_empty_array_yields_none() {
    let ports = resolve_ports(None, Some(vec![]));
    assert!(ports.is_none());
}

#[test]
fn resolve_ports_empty_name_and_protocol_strings_are_dropped() {
    let list = vec![PortInput {
        port: 8080,
        name: Some("".to_string()),
        protocol: Some("".to_string()),
    }];
    let ports = resolve_ports(None, Some(list)).expect("some ports");
    assert_eq!(ports.len(), 1);
    assert!(ports[0].name.is_none());
    assert!(ports[0].protocol.is_none());
}

#[test]
fn resolve_ports_udp_protocol_is_upper_cased() {
    let list = vec![PortInput {
        port: 53,
        name: Some("dns".to_string()),
        protocol: Some("udp".to_string()),
    }];
    let ports = resolve_ports(None, Some(list)).expect("some ports");
    assert_eq!(ports[0].protocol.as_deref(), Some("UDP"));
}

// ---- annotations ----

/// What deckwatch writes on Deployments to keep track of what it did, and
/// nothing else: the opt-in keys of the deckwatch-plugin-* plugins share
/// deckwatch's domains (`deckwatch.io/`, `<plugin>.deckwatch.io/`).
#[test]
fn bookkeeping_annotations_are_deckwatchs_own_records_only() {
    for key in [
        "deckwatch.plugin-env/vault",
        "deckwatch.plugin-sidecar/vault",
        "deckwatch.plugin-sa/vault",
        "plugins.deckwatch.io/fields-owner",
        "observability.deckwatch.io/otel-env",
    ] {
        assert!(is_bookkeeping_annotation(key), "{key}");
    }
    for key in [
        "deckwatch.io/otel",
        "deckwatch.io/otel-application",
        "deckwatch.io/auto-rollback",
        "example.deckwatch.io/enabled",
        "aws.deckwatch.io/enabled",
        "s3.deckwatch.io/enabled",
        "rds.deckwatch.io/enabled",
        "sqs.deckwatch.io/enabled",
        "plugins.deckwatch.io/other",
        "observability.deckwatch.io/other",
        "deckwatch.plugin-envy",
        "kubectl.kubernetes.io/restartedAt",
    ] {
        assert!(!is_bookkeeping_annotation(key), "{key}");
    }
}

fn annotated(annotations: &[(&str, &str)]) -> Deployment {
    Deployment {
        metadata: ObjectMeta {
            annotations: (!annotations.is_empty()).then(|| {
                annotations
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect()
            }),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn changes(changes: &[(&str, Option<&str>)]) -> BTreeMap<String, Option<String>> {
    changes
        .iter()
        .map(|(k, v)| (k.to_string(), v.map(str::to_string)))
        .collect()
}

#[test]
fn merge_annotations_adds_replaces_removes_and_keeps() {
    let mut dep = annotated(&[("keep", "1"), ("replace", "old"), ("remove", "x")]);
    merge_annotations(
        &mut dep,
        changes(&[
            ("add", Some("new")),
            ("replace", Some("new")),
            ("remove", None),
            ("absent", None),
        ]),
    )
    .unwrap();
    assert_eq!(
        dep.metadata.annotations,
        annotated(&[("add", "new"), ("keep", "1"), ("replace", "new")])
            .metadata
            .annotations
    );

    // Removing the last one leaves no annotations at all.
    merge_annotations(
        &mut dep,
        changes(&[("add", None), ("keep", None), ("replace", None)]),
    )
    .unwrap();
    assert_eq!(dep.metadata.annotations, None);

    // No changes change nothing.
    let mut dep = annotated(&[]);
    merge_annotations(&mut dep, changes(&[])).unwrap();
    merge_annotations(&mut dep, changes(&[("absent", None)])).unwrap();
    assert_eq!(dep.metadata.annotations, None);
}

#[test]
fn merge_annotations_refuses_changes_to_bookkeeping_only() {
    let before = annotated(&[("deckwatch.plugin-sa/vault", "web-identity")]);
    for refused in [
        changes(&[("deckwatch.plugin-sa/vault", Some("admin"))]),
        changes(&[("deckwatch.plugin-sa/vault", None)]),
        changes(&[("deckwatch.plugin-sa/other", Some("admin"))]),
    ] {
        let mut dep = before.clone();
        let err = merge_annotations(&mut dep, refused).unwrap_err();
        assert!(matches!(err, AppError::BadRequest(_)), "{err}");
        assert_eq!(dep, before, "nothing changed");
    }

    // The value it has, or removing one it doesn't have, is no change.
    let mut dep = before.clone();
    merge_annotations(
        &mut dep,
        changes(&[
            ("deckwatch.plugin-sa/vault", Some("web-identity")),
            ("deckwatch.plugin-env/vault", None),
        ]),
    )
    .unwrap();
    assert_eq!(dep, before);
}

#[test]
fn new_annotations_refuses_bookkeeping_and_drops_an_empty_map() {
    assert_eq!(new_annotations(None).unwrap(), None);
    assert_eq!(new_annotations(Some(BTreeMap::new())).unwrap(), None);
    let opt_in = BTreeMap::from([("deckwatch.io/otel".to_string(), "enabled".to_string())]);
    assert_eq!(new_annotations(Some(opt_in.clone())).unwrap(), Some(opt_in));
    let err = new_annotations(Some(BTreeMap::from([
        (
            "observability.deckwatch.io/otel-env".to_string(),
            "{}".to_string(),
        ),
        (
            "plugins.deckwatch.io/fields-owner".to_string(),
            "db".to_string(),
        ),
    ])))
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Invalid request: annotations observability.deckwatch.io/otel-env, \
         plugins.deckwatch.io/fields-owner are deckwatch's own bookkeeping (they record what \
         plugins and deckwatch's reconcilers changed) and can't be changed here; leave them out \
         of `annotations`"
    );
}
