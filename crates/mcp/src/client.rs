//! Thin wrapper around `reqwest::Client` that knows how to talk to the
//! `daruma-server` HTTP surface — every tool handler funnels its HTTP
//! work through this client so the auth bearer is set in exactly one
//! place.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use daruma_shared::AgentId;

use crate::open_tasks::OpenTask;
use serde_json::{json, Value};

/// HTTP-hop client used by every tool handler.
#[derive(Clone)]
pub struct ApiClient {
    base: String,
    token: String,
    /// Logical workspace scope sent as `X-Daruma-Workspace-Id`.
    workspace_id: Option<String>,
    /// Non-secret request selector, never the authenticated runtime identity.
    logical_agent_id: Option<uuid::Uuid>,
    http: reqwest::Client,
    /// Stable per-session agent id so every command this MCP process dispatches
    /// can be grouped under a single `Actor::Agent`. Generated once when the
    /// client is built; the server stores it on every emitted event.
    agent_id: String,
    /// Whether `agent_id` came from the authenticated server principal. Hosted
    /// MCP clients are pinned at construction; stdio clients resolve it through
    /// the hosted MCP surface when workspace info is requested.
    agent_id_is_authenticated: bool,
    /// MCP client this session serves (`clientInfo.name`), forwarded as
    /// `X-Daruma-Client` so the server attributes emitted events to it.
    client_name: Option<String>,
    /// Session-scoped dedup cache (task D): object id → the version this
    /// session was last handed the object *in full*, paired with the
    /// `updated_at` reported back as `since`. Shared across `.clone()`s
    /// via `Arc<Mutex<_>>` so every clone of this client sees the same session
    /// memory. The session boundary is exactly one `ApiClient`: on stdio that
    /// is the whole MCP process (one client for the process lifetime); on the
    /// HTTP transport a fresh client is built per request, so the cache starts
    /// empty and dedup simply degrades to always-full responses — safe because
    /// dedup is opt-in (see `crate::tools`).
    dedup_cache: Arc<Mutex<HashMap<String, DedupEntry>>>,
    /// Open tasks the hosting server already read in-process for this
    /// `initialize` (see [`Self::with_open_tasks`]); `None` → HTTP lookup.
    open_tasks: Option<Vec<OpenTask>>,
}

/// One dedup cache entry: the version the session holds in full and the
/// `updated_at` it was emitted at.
#[derive(Clone)]
struct DedupEntry {
    version: String,
    since: String,
}

impl ApiClient {
    /// `base` is the server's root (no trailing slash), e.g.
    /// `http://localhost:8080`. `token` is the bearer.
    pub fn new(base: impl Into<String>, token: impl Into<String>) -> Self {
        // Не удалять: тесты обходят main, а reqwest с `rustls-no-provider`
        // паникует, если CryptoProvider::get_default() пуст.
        let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();

        Self {
            base: base.into(),
            token: token.into(),
            workspace_id: None,
            logical_agent_id: None,
            http: reqwest::Client::new(),
            agent_id: fresh_agent_id(),
            agent_id_is_authenticated: false,
            client_name: None,
            dedup_cache: Arc::new(Mutex::new(HashMap::new())),
            open_tasks: None,
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// Attach a logical workspace UUID.
    pub fn with_workspace_id(mut self, workspace_id: impl Into<String>) -> Self {
        let id = workspace_id.into();
        if !id.trim().is_empty() {
            self.workspace_id = Some(id);
        }
        self
    }

    /// Select a user-owned logical label without changing runtime authority.
    pub fn with_logical_agent_id(mut self, id: uuid::Uuid) -> Self {
        self.logical_agent_id = Some(id);
        self
    }

    pub fn logical_agent_id(&self) -> Option<uuid::Uuid> {
        self.logical_agent_id
    }

    /// Name the MCP client this session serves; blank names are ignored.
    pub fn with_client_name(mut self, client: impl Into<String>) -> Self {
        let client = client.into();
        if !client.trim().is_empty() {
            self.client_name = Some(client.trim().to_string());
        }
        self
    }

    /// Pin this MCP client's session identity to an authenticated principal.
    /// Hosted transports use this so rebuilding a client per HTTP request does
    /// not manufacture a new claim/run identity.
    pub fn with_agent_id(mut self, agent_id: AgentId) -> Self {
        self.agent_id = agent_id.as_uuid().to_string();
        self.agent_id_is_authenticated = true;
        self
    }

    /// Build from a pre-existing `reqwest::Client` (lets the binary
    /// configure a user-agent / pool once).
    pub fn with_http(
        base: impl Into<String>,
        token: impl Into<String>,
        http: reqwest::Client,
    ) -> Self {
        Self {
            base: base.into(),
            token: token.into(),
            workspace_id: None,
            logical_agent_id: None,
            http,
            agent_id: fresh_agent_id(),
            agent_id_is_authenticated: false,
            client_name: None,
            dedup_cache: Arc::new(Mutex::new(HashMap::new())),
            open_tasks: None,
        }
    }

    /// Hand `initialize` the agent's open tasks read by the hosting server
    /// itself. The HTTP lookup would come back through the server's rate
    /// limiter and spend the caller's tool-call budget on every handshake.
    pub fn with_open_tasks(mut self, open: Vec<OpenTask>) -> Self {
        self.open_tasks = Some(open);
        self
    }

    /// Open tasks pinned by [`Self::with_open_tasks`], if any.
    pub fn preloaded_open_tasks(&self) -> Option<&[OpenTask]> {
        self.open_tasks.as_deref()
    }

    /// Stable MCP process agent id (UUID string).
    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    /// Return the token-bound agent identity enforced by the HTTP server.
    ///
    /// Hosted MCP dispatch pins that identity with [`Self::with_agent_id`], so
    /// this is a local read there. A stdio client has no access to the decoded
    /// bearer principal, therefore it asks the existing hosted MCP endpoint for
    /// `daruma_workspace_info`. The hosted hop is pinned before dispatch and
    /// cannot recurse into another lookup.
    pub async fn authenticated_agent_id(&self) -> anyhow::Result<String> {
        if self.agent_id_is_authenticated {
            return Ok(self.agent_id.clone());
        }

        let workspace = self.hosted_workspace_info().await?;
        let agent_id = workspace
            .get("mcp_agent_id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("hosted MCP workspace info has no mcp_agent_id"))?;
        agent_id
            .parse::<AgentId>()
            .map_err(|err| anyhow::anyhow!("hosted MCP returned invalid mcp_agent_id: {err}"))?;
        Ok(agent_id.to_string())
    }

    pub(crate) fn binding_client(&self) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !self.token.trim().is_empty() && self.logical_agent_id.is_none(),
            "expected an authenticated client without a selector"
        );
        let mut client = self.clone();
        client.http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(client)
    }

    pub(crate) fn workspace_header(&self) -> Option<&str> {
        self.workspace_id.as_deref()
    }

    pub(crate) async fn hosted_workspace_info(&self) -> anyhow::Result<Value> {
        let response = self
            .post_json(
                "/v1/mcp",
                json!({
                    "jsonrpc": "2.0",
                    "id": "stdio-identity",
                    "method": "tools/call",
                    "params": {
                        "name": "daruma_workspace_info",
                        "arguments": {}
                    }
                }),
            )
            .await?;
        let text = response
            .pointer("/result/content/0/text")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("hosted MCP identity response has no text payload"))?;
        anyhow::ensure!(
            response.get("error").is_none()
                && matches!(
                    response.pointer("/result/isError"),
                    None | Some(Value::Bool(false))
                ),
            "hosted workspace lookup failed"
        );
        Ok(serde_json::from_str(text)?)
    }

    /// Session dedup lookup (task D). Given an object `id` and its current
    /// version, decide whether this session was already handed the same
    /// object in full at the same version:
    ///
    /// * `Some(since)` — HIT: unchanged since `since` (the `updated_at`
    ///   recorded at the earlier full emission). The caller should return the
    ///   compact `unchanged` marker instead of the payload.
    /// * `None` — MISS: the object is new to this session, its version
    ///   changed, or the earlier emission was only a `max_tokens` excerpt.
    ///
    /// A lookup never records anything: the caller calls [`Self::dedup_record`]
    /// only after it knows the response it emits is the complete object, so a
    /// truncated excerpt can never be answered with `unchanged` later.
    ///
    /// `version` must cover the whole returned payload, not just the object's
    /// own `updated_at`: a plan's detail carries progress and membership that
    /// change without bumping `plan.updated_at` (see `crate::tools`).
    pub fn dedup_lookup(&self, id: &str, version: &str) -> Option<String> {
        let cache = match self.dedup_cache.lock() {
            Ok(guard) => guard,
            // A poisoned lock only means a prior panic while holding it; dedup is
            // a best-effort optimisation, so the cache contents are still usable.
            Err(poisoned) => poisoned.into_inner(),
        };
        match cache.get(id) {
            Some(entry) if entry.version == version => Some(entry.since.clone()),
            _ => None,
        }
    }

    /// Record that this session was just handed `id` **in full** at `version`,
    /// last changed at `since` (task D). Call it only for complete payloads —
    /// never for a `max_tokens` excerpt — so a later `dedup` read can trust it.
    pub fn dedup_record(&self, id: &str, version: &str, since: &str) {
        let mut cache = match self.dedup_cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        cache.insert(
            id.to_string(),
            DedupEntry {
                version: version.to_string(),
                since: since.to_string(),
            },
        );
    }

    /// Wire-format Actor for every command this process dispatches.
    /// Matches `Actor::Agent` in `daruma-domain` (serde tag = "kind").
    fn actor_json(&self) -> Value {
        json!({ "kind": "agent", "id": self.agent_id, "name": "mcp" })
    }

    /// POST a command to `/v1/commands` with the MCP agent as the actor,
    /// so emitted events carry `Actor::Agent { name: "mcp" }` instead of
    /// falling back to the serde-default `Actor::User`.
    pub async fn post_command(&self, command: Value) -> anyhow::Result<Value> {
        self.post_command_with_id(command, None).await
    }

    pub(crate) async fn post_command_with_id(
        &self,
        command: Value,
        key: Option<uuid::Uuid>,
    ) -> anyhow::Result<Value> {
        let mut body = json!({ "command": command, "actor": self.actor_json() });
        if let Some(key) = key {
            body["client_command_id"] = json!(key);
        }
        let resp = self.post_json("/v1/commands", body).await?;
        Ok(enrich_mutation_response(resp))
    }

    /// Ask the server to resolve-or-provision the default project for an exact
    /// `scope_path` (`POST /v1/repo-scopes/provision`). Returns the project id
    /// when one is bound or freshly provisioned, else `None` — including when
    /// the feature is off or the server predates the endpoint. Best-effort: any
    /// error degrades to `None` so callers fall back to their normal error.
    pub async fn provision_repo_scope(&self, scope_path: &str) -> Option<String> {
        let resp = self
            .post_json(
                "/v1/repo-scopes/provision",
                json!({ "scope_path": scope_path }),
            )
            .await
            .ok()?;
        resp.get("project_id")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base.trim_end_matches('/'), path)
    }

    fn auth(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let mut builder = builder
            .bearer_auth(&self.token)
            .header("X-Daruma-Plugin-Contract", "1");
        if let Some(client) = &self.client_name {
            builder = builder.header("X-Daruma-Client", client.as_str());
        }
        if let Some(id) = self.logical_agent_id {
            builder = builder.header(crate::logical_identity::HEADER, id.to_string());
        }
        match &self.workspace_id {
            Some(id) => builder.header("X-Daruma-Workspace-Id", id.as_str()),
            None => builder,
        }
    }

    pub async fn get_json(&self, path: &str) -> anyhow::Result<Value> {
        let resp = self.auth(self.http.get(self.url(path))).send().await?;
        as_json(resp).await
    }

    pub async fn post_json(&self, path: &str, body: Value) -> anyhow::Result<Value> {
        let resp = self
            .auth(self.http.post(self.url(path)))
            .json(&body)
            .send()
            .await?;
        Ok(enrich_mutation_response(as_json(resp).await?))
    }

    pub async fn put_json(&self, path: &str, body: Value) -> anyhow::Result<Value> {
        let resp = self
            .auth(self.http.put(self.url(path)))
            .json(&body)
            .send()
            .await?;
        as_json(resp).await
    }

    pub async fn patch_json(&self, path: &str, body: Value) -> anyhow::Result<Value> {
        let resp = self
            .auth(self.http.patch(self.url(path)))
            .json(&body)
            .send()
            .await?;
        Ok(enrich_mutation_response(as_json(resp).await?))
    }

    pub async fn delete_json(&self, path: &str) -> anyhow::Result<Value> {
        let resp = self.auth(self.http.delete(self.url(path))).send().await?;
        Ok(enrich_mutation_response(as_json(resp).await?))
    }
}

/// Render an `AgentId` as the bare UUID string — that's the wire format
/// `Actor::Agent { id }` uses on the server (AgentId is `#[serde(transparent)]`).
fn fresh_agent_id() -> String {
    AgentId::new().as_uuid().to_string()
}

#[derive(Debug)]
pub(crate) struct HttpFailure {
    pub status: reqwest::StatusCode,
    pub body: String,
}

impl std::fmt::Display for HttpFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}: {}", self.status, self.body)
    }
}

impl HttpFailure {
    pub(crate) fn definitive_client_error(&self) -> bool {
        self.status.is_client_error() && self.status != reqwest::StatusCode::REQUEST_TIMEOUT
    }
}

impl std::error::Error for HttpFailure {}

async fn as_json(resp: reqwest::Response) -> anyhow::Result<Value> {
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        return Err(HttpFailure { status, body: text }.into());
    }
    if text.is_empty() {
        return Ok(Value::Null);
    }
    Ok(serde_json::from_str(&text)?)
}

fn enrich_mutation_response(mut value: Value) -> Value {
    let Some(obj) = value.as_object_mut() else {
        return value;
    };
    if obj.get("success").and_then(Value::as_bool) != Some(true) {
        return value;
    }

    let ids = collect_entity_ids(obj.get("data"));
    if ids.is_empty() {
        return value;
    }

    if matches!(obj.get("data"), Some(Value::Null)) {
        obj.insert("data".to_string(), Value::Object(Default::default()));
    }
    if let Some(data) = obj.get_mut("data").and_then(Value::as_object_mut) {
        for (key, id) in &ids {
            data.entry((*key).to_string()).or_insert_with(|| json!(id));
        }
    }
    for (key, id) in ids {
        obj.entry(key.to_string()).or_insert_with(|| json!(id));
    }
    value
}

fn collect_entity_ids(data: Option<&Value>) -> Vec<(&'static str, String)> {
    let mut ids = Vec::new();
    let Some(data) = data else {
        return ids;
    };

    collect_ids_from_value(data, &mut ids);
    if let Some(events) = data.as_array() {
        for event in events {
            if let Some(payload) = event.get("payload") {
                collect_ids_from_event_payload(payload, &mut ids);
            }
        }
    }
    dedupe_ids(ids)
}

fn collect_ids_from_value(value: &Value, ids: &mut Vec<(&'static str, String)>) {
    for (key, pointer) in [
        ("task_id", "/task/id"),
        ("project_id", "/project/id"),
        ("plan_id", "/plan/id"),
        ("run_id", "/run/id"),
        ("session_id", "/session/id"),
        ("document_id", "/document/id"),
        ("comment_id", "/comment/id"),
        ("relation_id", "/relation/id"),
    ] {
        push_id(ids, key, value.pointer(pointer).and_then(Value::as_str));
    }

    for key in [
        "task_id",
        "project_id",
        "plan_id",
        "run_id",
        "session_id",
        "document_id",
        "comment_id",
        "relation_id",
    ] {
        push_id(ids, key, value.get(key).and_then(Value::as_str));
    }
}

fn collect_ids_from_event_payload(payload: &Value, ids: &mut Vec<(&'static str, String)>) {
    match payload.get("type").and_then(Value::as_str) {
        Some("task_created") => push_id(
            ids,
            "task_id",
            payload.pointer("/task/id").and_then(Value::as_str),
        ),
        Some("project_created") => push_id(
            ids,
            "project_id",
            payload.pointer("/project/id").and_then(Value::as_str),
        ),
        Some("plan_created") => push_id(
            ids,
            "plan_id",
            payload.pointer("/plan/id").and_then(Value::as_str),
        ),
        Some("run_started") => push_id(
            ids,
            "run_id",
            payload.pointer("/run/id").and_then(Value::as_str),
        ),
        Some("agent_session_started") => push_id(
            ids,
            "session_id",
            payload.pointer("/session/id").and_then(Value::as_str),
        ),
        Some("document_created") => push_id(
            ids,
            "document_id",
            payload.pointer("/document/id").and_then(Value::as_str),
        ),
        Some("comment_added") => push_id(
            ids,
            "comment_id",
            payload.pointer("/comment/id").and_then(Value::as_str),
        ),
        Some("task_linked") => push_id(
            ids,
            "relation_id",
            payload.get("relation_id").and_then(Value::as_str),
        ),
        _ => {}
    }
}

fn push_id(ids: &mut Vec<(&'static str, String)>, key: &'static str, value: Option<&str>) {
    if let Some(value) = value {
        if !value.is_empty() {
            ids.push((key, value.to_string()));
        }
    }
}

fn dedupe_ids(ids: Vec<(&'static str, String)>) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    for (key, value) in ids {
        if !out
            .iter()
            .any(|(existing_key, existing_value)| *existing_key == key && existing_value == &value)
        {
            out.push((key, value));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdio_client_identity_is_stable_for_the_process_and_its_clones() {
        let client = ApiClient::new("http://localhost", "token");
        let clone = client.clone();
        assert_eq!(client.agent_id(), clone.agent_id());
        assert!(client.agent_id().parse::<AgentId>().is_ok());

        let next_process = ApiClient::new("http://localhost", "token");
        assert_ne!(client.agent_id(), next_process.agent_id());
    }
}
