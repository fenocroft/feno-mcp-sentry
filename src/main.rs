use anyhow::Result;
use feno_plugin_sdk::events::{
    CursorCodec, EventDescriptor, EventOccurrence, EventsPollPage, McpEventDeliveryMode,
    Sep3415Error, Sep3415EventSource, now_ms,
};
use feno_plugin_sdk::{ToolPlugin, async_trait};
use serde_json::Value;

struct Plugin(feno_mcp_sentry::Sentry);

#[async_trait]
impl ToolPlugin for Plugin {
    fn tools(&self) -> Vec<Value> {
        feno_mcp_sentry::tool_definitions()
    }
    async fn call(&self, name: &str, arguments: Value) -> Result<Value> {
        self.0.call_tool(name, arguments).await
    }
}

#[async_trait]
impl Sep3415EventSource for Plugin {
    fn descriptors(&self) -> Vec<EventDescriptor> {
        let schema = || {
            serde_json::json!({
                "type":"object",
                "properties":{
                    "project":{"type":"string"},
                    "environment":{"type":"string"},
                    "level":{"type":"string"}
                },
                "required":["project"],
                "additionalProperties":false
            })
        };
        vec![
            EventDescriptor {
                name: "issue.new".into(),
                description: "A new Sentry/GlitchTip issue was detected.".into(),
                input_schema: schema(),
                delivery: vec![McpEventDeliveryMode::Poll, McpEventDeliveryMode::Push],
            },
            EventDescriptor {
                name: "issue.regression".into(),
                description: "A resolved Sentry/GlitchTip issue regressed.".into(),
                input_schema: schema(),
                delivery: vec![McpEventDeliveryMode::Poll, McpEventDeliveryMode::Push],
            },
        ]
    }

    async fn poll_events(
        &self,
        event_name: &str,
        arguments: &Value,
        cursor: Option<&str>,
        _max_age_ms: Option<u64>,
        limit: usize,
    ) -> Result<EventsPollPage, Sep3415Error> {
        if !matches!(event_name, "issue.new" | "issue.regression") {
            return Err(Sep3415Error::invalid_params("unknown event"));
        }
        let project = arguments
            .get("project")
            .and_then(Value::as_str)
            .ok_or_else(|| Sep3415Error::invalid_params("project is required"))?;
        let scope_data = serde_json::json!({"event":event_name,"arguments":arguments});
        let codec = CursorCodec::new(self.0.cursor_key())
            .map_err(|e| Sep3415Error::upstream(e.to_string()))?
            .scoped(scope_data.to_string());
        let Some(encoded) = cursor else {
            return Ok(EventsPollPage::bootstrap(
                codec
                    .encode(now_ms(), "")
                    .map_err(|e| Sep3415Error::upstream(e.to_string()))?,
            ));
        };
        let watermark = codec
            .decode(encoded)
            .map_err(|_| Sep3415Error::InvalidCursor)?;
        let mut query = if event_name == "issue.regression" {
            "is:regressed".to_owned()
        } else {
            "is:unresolved".to_owned()
        };
        if let Some(environment) = arguments.get("environment").and_then(Value::as_str) {
            if environment.len() > 200 || environment.contains(['\n', '\r']) {
                return Err(Sep3415Error::invalid_params("invalid environment filter"));
            }
            query.push_str(&format!(
                " environment:\"{}\"",
                environment.replace('\\', "\\\\").replace('"', "\\\"")
            ));
        }
        if let Some(level) = arguments.get("level").and_then(Value::as_str) {
            if !["fatal", "error", "warning", "info", "debug", "critical"].contains(&level) {
                return Err(Sep3415Error::invalid_params("invalid level filter"));
            }
            query.push_str(&format!(" level:{level}"));
        }
        let issues = self
            .0
            .poll_issue_events(project, &query, 1000)
            .await
            .map_err(|e| Sep3415Error::upstream(e.to_string()))?;
        let mut candidates = Vec::new();
        let mut latest_ms = watermark.ts_ms;
        let mut latest_id = watermark.last_id.clone();
        for issue in issues {
            let timestamp = issue
                .get(if event_name == "issue.new" {
                    "firstSeen"
                } else {
                    "lastSeen"
                })
                .and_then(Value::as_str)
                .unwrap_or("");
            let parsed = time::OffsetDateTime::parse(
                timestamp,
                &time::format_description::well_known::Rfc3339,
            )
            .ok();
            let Some(parsed) = parsed else { continue };
            let timestamp_ms =
                u64::try_from(parsed.unix_timestamp_nanos().max(0) / 1_000_000).unwrap_or(u64::MAX);
            let id = issue.get("id").and_then(Value::as_str).unwrap_or("");
            if timestamp_ms < watermark.ts_ms
                || (timestamp_ms == watermark.ts_ms && id <= watermark.last_id.as_str())
            {
                continue;
            }
            let safe_issue = safe_issue(&issue);
            candidates.push((
                timestamp_ms,
                id.to_string(),
                EventOccurrence {
                    event_id: format!("{event_name}:{id}:{timestamp}"),
                    name: event_name.into(),
                    timestamp: timestamp.into(),
                    data: safe_issue,
                    cursor: None,
                },
            ));
            if timestamp_ms > latest_ms || (timestamp_ms == latest_ms && id > latest_id.as_str()) {
                latest_ms = timestamp_ms;
                latest_id = id.to_string();
            }
        }
        candidates.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        let page_limit = limit.clamp(1, 100);
        let has_more = candidates.len() > page_limit;
        if has_more
            && let Some((timestamp_ms, id, _)) = candidates.get(page_limit.saturating_sub(1))
        {
            latest_ms = *timestamp_ms;
            latest_id = id.clone();
        }
        let events: Vec<_> = candidates
            .into_iter()
            .take(page_limit)
            .map(|(_, _, event)| event)
            .collect();
        let next = codec
            .encode(latest_ms, &latest_id)
            .map_err(|e| Sep3415Error::upstream(e.to_string()))?;
        Ok(EventsPollPage {
            events,
            cursor: Some(next),
            has_more,
            next_poll_ms: Some(30_000),
            truncated: false,
        })
    }
}

fn safe_issue(issue: &Value) -> Value {
    let bounded_text = |key: &str, max: usize| {
        issue
            .get(key)
            .and_then(Value::as_str)
            .map(|s| s.chars().take(max).collect::<String>())
    };
    let scalar = |key: &str, max: usize| match &issue[key] {
        Value::String(s) => Value::String(s.chars().take(max).collect()),
        Value::Number(n) => Value::Number(n.clone()),
        Value::Bool(b) => Value::Bool(*b),
        _ => Value::Null,
    };
    serde_json::json!({
        "id":bounded_text("id", 100),
        "title":bounded_text("title", 500),
        "shortId":bounded_text("shortId", 100),
        "level":scalar("level", 40),
        "status":scalar("status", 40),
        "count":scalar("count", 40),
        "userCount":scalar("userCount", 40),
        "firstSeen":bounded_text("firstSeen", 100),
        "lastSeen":bounded_text("lastSeen", 100),
        "project":{"slug":issue.pointer("/project/slug").and_then(Value::as_str).map(|s|s.chars().take(100).collect::<String>())},
        "environment":scalar("environment", 100),
        "culprit":bounded_text("culprit", 500),
        "release":issue.pointer("/lastRelease/version").and_then(Value::as_str).map(|s|s.chars().take(200).collect::<String>())
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    feno_plugin_sdk::init_tracing();
    if feno_plugin_sdk::handle_tools_json(feno_mcp_sentry::tool_definitions)? {
        return Ok(());
    }
    feno_plugin_sdk::serve_tools_events(Plugin(feno_mcp_sentry::Sentry::from_env()?)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        extract::{Query, State},
        http::{HeaderMap, HeaderValue},
        routing::get,
    };
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    type RecordedRequests = Vec<(HashMap<String, String>, Option<String>)>;

    #[derive(Clone, Default)]
    struct MockState(Arc<Mutex<RecordedRequests>>);

    async fn issues(
        State(state): State<MockState>,
        Query(query): Query<HashMap<String, String>>,
        headers: HeaderMap,
    ) -> (HeaderMap, axum::Json<Value>) {
        let auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        state.0.lock().unwrap().push((query.clone(), auth));
        let mut response_headers = HeaderMap::new();
        if !query.contains_key("cursor") {
            response_headers.insert("link", HeaderValue::from_static("</api/0/projects/acme/web/issues/?query=is%3Aunresolved%20environment%3A%22prod%22%20level%3Aerror&limit=100&sort=date&cursor=page2>; rel=\"next\"; results=\"true\""));
            (
                response_headers,
                axum::Json(serde_json::json!([
                    {"id":"101","title":"First","status":"unresolved","level":"error","firstSeen":"2026-06-01T00:00:00Z","lastSeen":"2026-06-02T00:00:00Z","environment":"prod","project":{"slug":"web"},"description":"sntrys_test_token_that_must_not_escape"},
                ])),
            )
        } else {
            (
                response_headers,
                axum::Json(serde_json::json!([
                    {"id":"102","title":"Second","status":"unresolved","level":"error","firstSeen":"2026-06-02T00:00:00Z","lastSeen":"2026-06-03T00:00:00Z","environment":"prod","project":{"slug":"web"}},
                ])),
            )
        }
    }

    async fn mock_server() -> (String, MockState, tokio::task::JoinHandle<()>) {
        let state = MockState::default();
        let app = Router::new()
            .route("/api/0/projects/{org}/{project}/issues/", get(issues))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/"), state, task)
    }

    fn make_plugin(base: &str) -> (Plugin, CursorCodec, &'static str) {
        let token = "sntrys_test_token_with_at_least_32_bytes";
        let sentry = feno_mcp_sentry::Sentry::new(base, "acme", token).unwrap();
        let scope = serde_json::json!({"event":"issue.new","arguments":{"project":"web","environment":"prod","level":"error"}}).to_string();
        let codec = CursorCodec::new(token.as_bytes()).unwrap().scoped(scope);
        (Plugin(sentry), codec, token)
    }

    #[test]
    fn event_projection_bounds_strings_and_omits_untrusted_fields() {
        let issue = serde_json::json!({
            "id":"123",
            "title":"x".repeat(10_000),
            "description":"secret token",
            "count":{"unexpected":"large object"},
            "project":{"slug":"web"}
        });
        let projected = safe_issue(&issue);
        assert_eq!(projected["title"].as_str().unwrap().len(), 500);
        assert!(projected.get("description").is_none());
        assert!(projected["count"].is_null());
        assert!(projected.to_string().len() < 2_000);
    }

    #[tokio::test]
    async fn real_issue_shape_filters_paginates_and_uses_first_seen() {
        let (base, state, task) = mock_server().await;
        let (plugin, codec, token) = make_plugin(&base);
        let filter = serde_json::json!({"project":"web","environment":"prod","level":"error"});
        let cursor = codec.encode(1_780_272_000_000, "").unwrap();
        let first = plugin
            .poll_events("issue.new", &filter, Some(&cursor), None, 1)
            .await
            .unwrap();
        assert_eq!(first.events.len(), 1);
        assert_eq!(first.events[0].data["id"], "101");
        assert_eq!(first.events[0].timestamp, "2026-06-01T00:00:00Z");
        assert!(first.has_more);
        assert!(!first.events[0].data.to_string().contains(token));

        let second = plugin
            .poll_events("issue.new", &filter, first.cursor.as_deref(), None, 1)
            .await
            .unwrap();
        assert_eq!(second.events.len(), 1);
        assert_eq!(second.events[0].data["id"], "102");
        assert_eq!(second.events[0].timestamp, "2026-06-02T00:00:00Z");
        assert!(!second.has_more);

        let requests = state.0.lock().unwrap();
        assert_eq!(requests.len(), 4); // two upstream pages on each event poll
        for (query, auth) in requests.iter() {
            assert_eq!(
                query["query"],
                "is:unresolved environment:\"prod\" level:error"
            );
            assert_eq!(auth.as_deref(), Some(format!("Bearer {token}").as_str()));
        }
        assert!(!first.cursor.as_ref().unwrap().contains(token));
        task.abort();
    }

    #[tokio::test]
    async fn regression_uses_later_last_seen_and_cursor_is_signed_and_scoped() {
        let (base, state, task) = mock_server().await;
        let (plugin, _, token) = make_plugin(&base);
        let args = serde_json::json!({"project":"web","environment":"prod","level":"error"});
        let scope = serde_json::json!({"event":"issue.regression","arguments":args}).to_string();
        let codec = CursorCodec::new(token.as_bytes()).unwrap().scoped(scope);
        let cursor = codec.encode(1_780_272_000_000, "").unwrap();
        let page = plugin
            .poll_events("issue.regression", &args, Some(&cursor), None, 50)
            .await
            .unwrap();
        // Test server returns firstSeen/lastSeen payloads; regression uses the later event time.
        assert_eq!(page.events[0].timestamp, "2026-06-02T00:00:00Z");
        assert_eq!(
            state.0.lock().unwrap()[0].0["query"],
            "is:regressed environment:\"prod\" level:error"
        );
        let tampered = format!("{}x", cursor);
        assert!(matches!(
            plugin
                .poll_events("issue.regression", &args, Some(&tampered), None, 10)
                .await,
            Err(Sep3415Error::InvalidCursor)
        ));
        task.abort();
    }
}
