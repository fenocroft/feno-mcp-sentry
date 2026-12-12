use anyhow::{Context, Result, bail};
use reqwest::{Client, Method};
use serde_json::{Value, json};
use std::{env, time::Duration};
use url::Url;

pub fn tool_definitions() -> Vec<Value> {
    vec![
        tool(
            "list_issues",
            "List Sentry or GlitchTip issues.",
            json!({"type":"object","properties":{"project":{"type":"string"},"query":{"type":"string"},"environment":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":100}}}),
            true,
        ),
        tool(
            "get_latest_event",
            "Get exception details, compact in-app stacktrace, and recent breadcrumbs.",
            json!({"type":"object","properties":{"issue_id":{"type":"string"},"include_system_frames":{"type":"boolean"}},"required":["issue_id"]}),
            true,
        ),
        tool(
            "list_issue_hashes_or_events",
            "List issue frequency and first/last seen timeline across releases.",
            json!({"type":"object","properties":{"issue_id":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":100}},"required":["issue_id"]}),
            true,
        ),
        tool(
            "update_issue_status",
            "Update an issue status.",
            json!({"type":"object","properties":{"issue_id":{"type":"string"},"status":{"type":"string","enum":["resolved","resolvedInNextRelease","ignored"]}},"required":["issue_id","status"]}),
            false,
        ),
        tool(
            "post_issue_note",
            "Add a note to an issue.",
            json!({"type":"object","properties":{"issue_id":{"type":"string"},"text":{"type":"string","maxLength":10000}},"required":["issue_id","text"]}),
            false,
        ),
    ]
}

fn tool(name: &str, description: &str, input_schema: Value, read_only: bool) -> Value {
    json!({"name":name,"description":description,"inputSchema":input_schema,"annotations":{"readOnlyHint":read_only}})
}

#[derive(Clone)]
pub struct Sentry {
    client: Client,
    base: Url,
    org: String,
    token: String,
}

impl Sentry {
    pub fn from_env() -> Result<Self> {
        let token = env::var("SENTRY_AUTH_TOKEN").context("SENTRY_AUTH_TOKEN is required")?;
        let org = env::var("SENTRY_ORG").context("SENTRY_ORG is required")?;
        let base = env::var("SENTRY_URL").unwrap_or_else(|_| "https://sentry.io".into());
        Self::new(&base, &org, &token)
    }

    pub fn new(base: &str, org: &str, token: &str) -> Result<Self> {
        validate_segment(org)?;
        if token.is_empty() {
            bail!("SENTRY_AUTH_TOKEN must not be empty")
        }
        let mut base = Url::parse(base)?;
        if !matches!(base.scheme(), "https" | "http") {
            bail!("SENTRY_URL must use HTTP(S)")
        }
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        let client = Client::builder().timeout(Duration::from_secs(20)).build()?;
        Ok(Self {
            client,
            base,
            org: org.to_string(),
            token: token.to_string(),
        })
    }

    async fn request(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
        let url = self.base.join(path)?;
        let mut req = self
            .client
            .request(method, url)
            .header("Authorization", format!("Bearer {}", self.token));
        if let Some(body) = body {
            req = req.json(&body);
        }
        let response = req.send().await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        if bytes.len() > 2 * 1024 * 1024 {
            bail!("Sentry response exceeded 2 MiB")
        }
        if !status.is_success() {
            bail!(
                "Sentry API returned {status}: {}",
                String::from_utf8_lossy(&bytes)
                    .replace(&self.token, "[REDACTED]")
                    .chars()
                    .take(500)
                    .collect::<String>()
            )
        }
        let mut value: Value = serde_json::from_slice(&bytes)?;
        scrub_token(&mut value, &self.token);
        Ok(value)
    }

    // Explicit token constructor is useful for tests and avoids process-global credentials.
    pub fn with_token(mut self, token: &str) -> Self {
        self.token = token.to_string();
        self
    }

    pub fn cursor_key(&self) -> &[u8] {
        self.token.as_bytes()
    }

    fn issue_path(&self, id: &str, suffix: &str) -> Result<String> {
        validate_segment(id)?;
        Ok(format!("api/0/issues/{id}/{suffix}"))
    }

    pub async fn call_tool(&self, name: &str, args: Value) -> Result<Value> {
        match name {
            "list_issues" => {
                let project = args.get("project").and_then(Value::as_str);
                if project.is_some_and(|p| validate_segment(p).is_err()) {
                    bail!("invalid project")
                }
                let path = if let Some(p) = project {
                    format!("api/0/projects/{}/{}/issues/", self.org, p)
                } else {
                    format!("api/0/organizations/{}/issues/", self.org)
                };
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .unwrap_or("is:unresolved");
                if query.len() > 500 {
                    bail!("query too long")
                }
                let limit = bounded(args.get("limit"), 25, 100);
                let mut req = self
                    .client
                    .get(self.base.join(&path)?)
                    .bearer_auth(&self.token)
                    .query(&[("query", query), ("limit", &limit.to_string())]);
                if let Some(env) = args.get("environment").and_then(Value::as_str) {
                    if env.len() > 200 {
                        bail!("environment too long")
                    }
                    req = req.query(&[("environment", env)]);
                }
                decode(req.send().await?, &self.token).await
            }
            "get_latest_event" => {
                let id = required_string(&args, "issue_id")?;
                let event = self
                    .request(Method::GET, &self.issue_path(id, "events/latest/")?, None)
                    .await?;
                Ok(compact_event(
                    &event,
                    args["include_system_frames"].as_bool().unwrap_or(false),
                ))
            }
            "list_issue_hashes_or_events" => {
                let id = required_string(&args, "issue_id")?;
                let limit = bounded(args.get("limit"), 25, 100);
                self.request(
                    Method::GET,
                    &format!("api/0/issues/{id}/events/?limit={limit}"),
                    None,
                )
                .await
            }
            "update_issue_status" => {
                let id = required_string(&args, "issue_id")?;
                let status = args["status"].as_str().unwrap_or("");
                if !["resolved", "resolvedInNextRelease", "ignored"].contains(&status) {
                    bail!("invalid status")
                }
                self.request(
                    Method::PUT,
                    &self.issue_path(id, "")?,
                    Some(json!({"status":status})),
                )
                .await
            }
            "post_issue_note" => {
                let id = required_string(&args, "issue_id")?;
                let text = args["text"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("text is required"))?;
                if text.trim().is_empty() || text.len() > 10_000 {
                    bail!("text must be 1..10000 bytes")
                }
                self.request(
                    Method::POST,
                    &self.issue_path(id, "comments/")?,
                    Some(json!({"text":text})),
                )
                .await
            }
            _ => bail!("unknown tool: {name}"),
        }
    }

    pub async fn poll_issue_events(
        &self,
        project: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<Value>> {
        validate_segment(project)?;
        let path = format!("api/0/projects/{}/{}/issues/", self.org, project);
        let mut next = Some(self.base.join(&path)?.to_string());
        let mut issues = Vec::new();
        let cap = limit.clamp(1, 5000);
        let mut pages = 0usize;
        let mut total_bytes = 0usize;
        while let Some(url) = next.take() {
            if pages >= 50 {
                bail!("Sentry issue pagination exceeded the 50-page safety limit")
            }
            let parsed = Url::parse(&url)?;
            if parsed.origin() != self.base.origin() {
                bail!("Sentry pagination link changed origin")
            }
            let mut request = self.client.get(parsed).bearer_auth(&self.token);
            if pages == 0 {
                request = request.query(&[("query", query), ("limit", "100"), ("sort", "date")]);
            }
            let response = request.send().await?;
            let status = response.status();
            let links = response
                .headers()
                .get(reqwest::header::LINK)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let bytes = response.bytes().await?;
            if bytes.len() > 2 * 1024 * 1024 {
                bail!("Sentry response exceeded 2 MiB")
            }
            total_bytes = total_bytes.saturating_add(bytes.len());
            if total_bytes > 8 * 1024 * 1024 {
                bail!("Sentry issue pagination exceeded the 8 MiB scan limit")
            }
            if !status.is_success() {
                bail!(
                    "Sentry API returned {status}: {}",
                    String::from_utf8_lossy(&bytes)
                        .replace(&self.token, "[REDACTED]")
                        .chars()
                        .take(500)
                        .collect::<String>()
                );
            }
            let body: Value = serde_json::from_slice(&bytes)?;
            if !body.is_array() {
                bail!("Sentry issue response must be an array")
            }
            let mut body = body;
            scrub_token(&mut body, &self.token);
            issues.extend(body.as_array().expect("validated array").iter().cloned());
            pages += 1;
            let has_next = links
                .as_deref()
                .and_then(next_link)
                .filter(|(_, results)| *results);
            if let Some((href, _)) = has_next {
                next = Some(self.base.join(href)?.to_string());
            }
            if issues.len() >= cap && next.is_some() {
                bail!("Sentry issue pagination exceeded the 5000-issue scan limit")
            }
            if issues.len() > cap {
                bail!("Sentry issue page exceeded the configured scan limit")
            }
        }
        Ok(issues)
    }
}

fn next_link(header: &str) -> Option<(&str, bool)> {
    header.split(',').find_map(|part| {
        let (url, params) = part.trim().split_once('>')?;
        let url = url.strip_prefix('<')?;
        let is_next = params.split(';').any(|p| p.trim() == "rel=\"next\"");
        let has_results = params.split(';').any(|p| p.trim() == "results=\"true\"");
        (is_next && has_results).then_some((url, true))
    })
}

async fn decode(response: reqwest::Response, token: &str) -> Result<Value> {
    let status = response.status();
    let bytes = response.bytes().await?;
    if bytes.len() > 2 * 1024 * 1024 {
        bail!("Sentry response exceeded 2 MiB")
    }
    if !status.is_success() {
        bail!(
            "Sentry API returned {status}: {}",
            String::from_utf8_lossy(&bytes)
                .replace(token, "[REDACTED]")
                .chars()
                .take(500)
                .collect::<String>()
        )
    }
    let mut value: Value = serde_json::from_slice(&bytes)?;
    scrub_token(&mut value, token);
    Ok(value)
}

fn scrub_token(value: &mut Value, token: &str) {
    if token.is_empty() {
        return;
    }
    match value {
        Value::String(s) => *s = s.replace(token, "[REDACTED]"),
        Value::Array(items) => items.iter_mut().for_each(|item| scrub_token(item, token)),
        Value::Object(items) => items.values_mut().for_each(|item| scrub_token(item, token)),
        _ => {}
    }
}

fn validate_segment(s: &str) -> Result<()> {
    if s.is_empty()
        || s.len() > 200
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    {
        bail!("invalid path segment")
    }
    Ok(())
}
fn required_string<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    let s = v
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("{key} is required"))?;
    validate_segment(s)?;
    Ok(s)
}
fn bounded(v: Option<&Value>, default: usize, max: usize) -> usize {
    v.and_then(Value::as_u64)
        .unwrap_or(default as u64)
        .clamp(1, max as u64) as usize
}

fn compact_event(event: &Value, include_system: bool) -> Value {
    fn short(value: &Value, max: usize) -> Value {
        value
            .as_str()
            .map(|s| json!(s.chars().take(max).collect::<String>()))
            .unwrap_or(Value::Null)
    }
    let values = event
        .get("entries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut exception = Value::Null;
    let mut frames = Vec::new();
    let mut breadcrumbs = Vec::new();
    for entry in values {
        match entry["type"].as_str().unwrap_or("") {
            "exception" => {
                exception = entry
                    .pointer("/data/values/0")
                    .cloned()
                    .unwrap_or(Value::Null)
            }
            "breadcrumbs" => {
                breadcrumbs = entry
                    .pointer("/data/values")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().rev().take(15).rev().cloned().collect())
                    .unwrap_or_default()
            }
            "threads" => {}
            _ => {}
        }
    }
    if exception.is_null() {
        exception = event
            .pointer("/exception/values/0")
            .cloned()
            .unwrap_or(Value::Null)
    }
    let raw = exception
        .pointer("/stacktrace/frames")
        .and_then(Value::as_array)
        .or_else(|| {
            event
                .pointer("/contexts/trace/frames")
                .and_then(Value::as_array)
        });
    let mut omitted = 0usize;
    if let Some(raw) = raw {
        for f in raw {
            if f["in_app"].as_bool() == Some(true) || include_system {
                if omitted > 0 {
                    frames.push(json!({"omitted_non_in_app_frames":omitted,"summary":format!("[... {omitted} non-in-app frames omitted ...]")}));
                    omitted = 0;
                }
                frames.push(json!({"in_app":f["in_app"],"filename":short(&f["filename"],500),"function":short(&f["function"],300),"line":f["lineNo"].as_u64().or(f["lineno"].as_u64()),"context_line":short(&f["context_line"],500)}));
            } else {
                omitted += 1;
            }
        }
    }
    if omitted > 0 {
        frames.push(json!({"omitted_non_in_app_frames":omitted,"summary":format!("[... {omitted} non-in-app frames omitted ...]")}));
    }
    let tags = event
        .get("tags")
        .and_then(Value::as_array)
        .map(|tags| {
            tags.iter()
                .filter(|t| {
                    ["environment", "server_name"].contains(&t["key"].as_str().unwrap_or(""))
                })
                .map(|t| {
                    (
                        t["key"].as_str().unwrap_or("").to_owned(),
                        short(&t["value"], 200),
                    )
                })
                .collect::<serde_json::Map<_, _>>()
        })
        .unwrap_or_default();
    let result = json!({"event_id":short(event.get("eventID").or_else(||event.get("id")).unwrap_or(&Value::Null),100),"timestamp":short(&event["dateCreated"],100),"release":short(&event["release"],200),"exception":{"type":short(&exception["type"],500),"value":short(&exception["value"],2000)},"tags":tags,"frames":frames,"breadcrumbs":breadcrumbs});
    // Bound output even for pathological upstream frame/context values.
    let mut out = result;
    out["breadcrumbs"] = json!(breadcrumbs);
    while out.to_string().len() > 12 * 1024 && !breadcrumbs.is_empty() {
        breadcrumbs.remove(0);
        out["breadcrumbs"] = json!(breadcrumbs);
    }
    if out.to_string().len() > 12 * 1024 {
        out["frames"] = json!([]);
        out["breadcrumbs"] = json!([]);
    }
    if out.to_string().len() > 12 * 1024 {
        out["exception"]["value"] = json!("(omitted: event output limit)");
        out["tags"] = json!({});
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compresses_middleware_and_keeps_application_frames() {
        let mut frames = vec![];
        for _ in 0..35 {
            frames.push(json!({"in_app":false,"filename":"framework.rs","function":"next"}));
        }
        frames.push(json!({"in_app":true,"filename":"src/main.rs","function":"run","lineno":9,"context_line":"panic!"}));
        let event = json!({"entries":[{"type":"exception","data":{"values":[{"type":"Oops","value":"bad","stacktrace":{"frames":frames}}]}},{"type":"breadcrumbs","data":{"values":(0..20).map(|i|json!({"message":i})).collect::<Vec<_>>()}}],"tags":[{"key":"environment","value":"prod"}]});
        let compact = compact_event(&event, false);
        let s = compact.to_string();
        assert!(s.contains("[... 35 non-in-app frames omitted ...]"));
        assert!(s.contains("src/main.rs"));
        assert!(!s.contains("framework.rs"));
        assert!(s.len() < 12 * 1024);
        assert_eq!(compact["breadcrumbs"].as_array().unwrap().len(), 15);
    }
    #[test]
    fn rejects_path_injection() {
        assert!(validate_segment("../other").is_err());
    }

    #[test]
    fn handles_glitchtip_payload_without_optional_metadata() {
        let event = json!({
            "id":"abc123",
            "dateCreated":"2026-01-02T03:04:05Z",
            "release":"deadbeef",
            "exception":{"values":[{"type":"RuntimeError","value":"broken","stacktrace":{"frames":[
                {"in_app":true,"filename":"app.py","function":"handler","lineno":17,"context_line":"raise RuntimeError()"}
            ]}}]}
        });
        let result = compact_event(&event, false);
        assert_eq!(result["event_id"], "abc123");
        assert_eq!(result["exception"]["type"], "RuntimeError");
        assert_eq!(result["release"], "deadbeef");
        assert_eq!(result["frames"][0]["line"], 17);
        assert!(result["breadcrumbs"].as_array().unwrap().is_empty());
        assert!(result["tags"].as_object().unwrap().is_empty());
    }

    #[test]
    fn latest_event_output_stays_bounded_for_large_fields() {
        let event = json!({
            "eventID":"event",
            "dateCreated":"2026-01-02T03:04:05Z",
            "release":"r".repeat(20_000),
            "tags":[{"key":"environment","value":"e".repeat(20_000)}],
            "entries":[
                {"type":"exception","data":{"values":[{"type":"E".repeat(10_000),"value":"v".repeat(50_000),"stacktrace":{"frames":[{"in_app":true,"filename":"f".repeat(20_000),"function":"g".repeat(20_000),"context_line":"c".repeat(20_000)}]}}]}},
                {"type":"breadcrumbs","data":{"values":(0..15).map(|_|json!({"message":"b".repeat(10_000)})).collect::<Vec<_>>()}}
            ]
        });
        assert!(compact_event(&event, true).to_string().len() < 12 * 1024);
    }
}
