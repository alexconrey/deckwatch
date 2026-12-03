use super::*;
use crate::plugin_fixture::capture::capture_async;
use crate::plugin_fixture::{enable_notifications, serve_webhook, test_state};

fn failing(namespace: &str, message: &str) -> NotificationEvent {
    NotificationEvent::PluginFailing {
        namespace: namespace.into(),
        application: if namespace.is_empty() { "" } else { "web" }.into(),
        plugin: "aws".into(),
        resource_id: "rds".into(),
        export: "provision".into(),
        code: "plugin.trap".into(),
        message: message.into(),
    }
}

#[test]
fn plugin_notifications_have_their_own_kinds_and_colors() {
    let f = failing("shop", "boom");
    assert_eq!(f.kind(), "plugin_failing");
    assert_eq!(color_for(&f), "danger");
    let r = NotificationEvent::PluginRecovered {
        namespace: "shop".into(),
        application: "web".into(),
        plugin: "aws".into(),
        resource_id: "".into(),
        export: "apply".into(),
    };
    assert_eq!(r.kind(), "plugin_recovered");
    assert_eq!(color_for(&r), "good");
    assert_eq!(
        r.text(),
        ":white_check_mark: Plugin recovered — `aws` on `shop/web` apply() works again"
    );
}

#[test]
fn a_plugin_that_failed_to_load_concerns_every_namespace() {
    assert_eq!(failing("shop", "x").namespace(), Some("shop"));
    assert_eq!(failing("", "x").namespace(), None);
    assert_eq!(
        failing("", "fetch failed").text(),
        ":rotating_light: Plugin failing — `aws` provision() — plugin.trap: fetch failed"
    );
}

/// Plugin text can't become a Slack mention or link.
#[test]
fn plugin_text_is_escaped_for_slack() {
    let text = failing("shop", "<!channel> see <https://evil.example|here> & more").text();
    assert_eq!(
        text,
        ":rotating_light: Plugin failing — `aws` on `shop/web` (rds) provision() — plugin.trap: \
         &lt;!channel&gt; see &lt;https://evil.example|here&gt; &amp; more"
    );
    let payload = build_payload(&failing("shop", "<!here>"));
    assert_eq!(payload["event_type"], "plugin_failing");
    assert_eq!(payload["event"]["event"], "plugin_failing");
    assert_eq!(payload["event"]["code"], "plugin.trap");
    assert!(!payload["text"].as_str().unwrap().contains("<!here>"));
}

/// Settings live in the database. The client used to read the old
/// ConfigMap, so nothing was ever sent.
#[tokio::test]
async fn notifications_use_the_settings_saved_in_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), vec![], None).await;
    let (url, received) = serve_webhook().await;
    let client = NotificationClient::new(state.clone());

    // Not configured: nothing is sent, and that's not an error.
    client.send_now(failing("shop", "boom")).await.unwrap();
    assert!(received.lock().unwrap().is_empty());

    enable_notifications(&state, &url).await;
    client
        .send_now(NotificationEvent::Test {
            source: "test".into(),
        })
        .await
        .unwrap();
    client.send_now(failing("shop", "boom")).await.unwrap();
    let kinds: Vec<String> = received
        .lock()
        .unwrap()
        .iter()
        .map(|b| b["event_type"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(kinds, vec!["test", "plugin_failing"]);
}

#[tokio::test]
async fn plugin_notifications_respect_the_event_type_and_namespace_filters() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), vec![], None).await;
    let (url, received) = serve_webhook().await;
    let mut settings = crate::handlers::settings::load_settings_from_db(&state).await;
    settings.notifications = Some(NotificationSettings {
        enabled: true,
        webhook_url: url,
        event_types: vec!["plugin_failing".into()],
        namespaces: vec!["prod".into()],
    });
    crate::handlers::settings::upsert_settings_to_db_pub(&state.db, &settings)
        .await
        .unwrap();
    let client = NotificationClient::new(state);

    client
        .send_now(failing("shop", "other namespace"))
        .await
        .unwrap();
    client.send_now(failing("prod", "sent")).await.unwrap();
    client
        .send_now(failing("", "plugin-wide: sent"))
        .await
        .unwrap();
    client
        .send_now(NotificationEvent::PluginRecovered {
            namespace: "prod".into(),
            application: "web".into(),
            plugin: "aws".into(),
            resource_id: "".into(),
            export: "apply".into(),
        })
        .await
        .unwrap();
    let messages: Vec<String> = received
        .lock()
        .unwrap()
        .iter()
        .map(|b| {
            b["event"]["message"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert_eq!(messages, vec!["sent", "plugin-wide: sent"]);
}

#[tokio::test]
async fn webhook_errors_leave_out_the_url() {
    // A port nothing listens on: the request fails before any response.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let url = format!("http://127.0.0.1:{port}/services/T000/B000/hook-path-token?k=query-token");
    let err = post_webhook(&reqwest::Client::new(), &url, &serde_json::json!({}))
        .await
        .expect_err("nothing listens on the port");
    let msg = format!("{err:#}");
    assert!(msg.starts_with("webhook request failed"), "{msg}");
    assert!(!msg.contains("hook-path-token"), "{msg}");
    assert!(!msg.contains("query-token"), "{msg}");
}

/// A webhook target that answers every POST with `status` and the body
/// `body` builds from the target's URL. Returns the URL.
async fn serve_failing_webhook(status: u16, body: impl FnOnce(&str) -> String) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    let body = body(&url);
    let status = axum::http::StatusCode::from_u16(status).unwrap();
    let app = axum::Router::new().route(
        "/hook",
        axum::routing::post(move || {
            let body = body.clone();
            async move { (status, body) }
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    url
}

/// The test endpoint fails with the target's status, never its body:
/// anyone who can set the webhook URL could otherwise read internal HTTP
/// responses through deckwatch (#341).
#[tokio::test]
async fn the_test_endpoint_returns_the_status_but_never_the_body() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), vec![], None).await;
    let url = serve_failing_webhook(500, |_| {
        "internal-only reply: instance token hunter2-internal".to_string()
    })
    .await;
    enable_notifications(&state, &url).await;

    let err = crate::handlers::settings::test_notification(axum::extract::State(state))
        .await
        .expect_err("the webhook answered 500");
    let message = err.to_string();
    assert!(
        message.ends_with("test notification failed: webhook returned 500 Internal Server Error"),
        "{message}"
    );

    // And the response the caller gets.
    let resp = axum::response::IntoResponse::into_response(err);
    assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    let body = String::from_utf8_lossy(&bytes);
    assert!(body.contains("webhook returned 500"), "{body}");
    assert!(!body.contains("internal-only"), "{body}");
    assert!(!body.contains("hunter2-internal"), "{body}");
}

/// The body goes to deckwatch's log instead: only its start, on one line,
/// with credentials in URLs and the webhook URL itself masked.
#[tokio::test]
async fn a_webhook_error_body_is_logged_truncated_and_redacted() {
    let url = serve_failing_webhook(403, |url| {
        format!(
            "denied\r\n\x1b[31mretry at https://admin:pw-9f2e@internal.example/x?sig=sig-7c1d or {url}\x1b[0m {}",
            "padding ".repeat(1000)
        )
    })
    .await;

    let (result, logs) = capture_async(post_webhook(
        &reqwest::Client::new(),
        &url,
        &serde_json::json!({}),
    ))
    .await;
    assert_eq!(
        format!("{:#}", result.expect_err("the webhook answered 403")),
        "webhook returned 403 Forbidden"
    );

    let warning = logs
        .iter()
        .find(|e| e.target == "deckwatch::notifications" && e.level == tracing::Level::WARN)
        .unwrap_or_else(|| panic!("no warning logged: {logs:#?}"));
    assert_eq!(warning.fields["status"], "403");
    let body = &warning.fields["body"];
    assert!(
        body.starts_with("denied retry at https://***@internal.example/x?sig=*** or ********"),
        "{body}"
    );
    for secret in ["pw-9f2e", "sig-7c1d", url.as_str()] {
        assert!(!body.contains(secret), "{secret} in {body}");
    }
    assert!(!body.contains(['\n', '\r', '\x1b']), "{body}");
    assert!(body.len() <= ERROR_BODY_LOG_BYTES, "{} bytes", body.len());
    assert!(
        body.ends_with(crate::plugin_events::TRUNCATION_MARKER),
        "{body}"
    );
}
