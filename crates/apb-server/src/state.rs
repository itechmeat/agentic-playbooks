use std::path::PathBuf;
use std::sync::Arc;

use apb_core::projects::{self, ProjectAccessError};
use apb_core::versioning::VersioningError;
use axum::extract::FromRef;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use tokio::sync::broadcast;

#[derive(Clone)]
pub struct AppState {
    /// A pinned single project root. `None` is the production, global-only
    /// dashboard: there is no project-scoped server, and every project-specific
    /// request resolves its root from the `?workspace=<id>` param through the
    /// project registry. `Some` exists only for the pinned-root test harness
    /// (and keeps the older single-project handler tests unchanged): with a
    /// pinned root, a request that omits `workspace` falls back to it.
    pub root: Option<Arc<PathBuf>>,
    pub events: broadcast::Sender<String>,
    /// Server-mode authentication (spec 2026-08-16-server-mode-design).
    /// Disabled by default, which is exactly today's local behavior;
    /// `run_server` attaches a populated state when keys exist.
    pub auth: Arc<crate::auth::AuthState>,
    /// How long a run start may wait for a busy workdir before the engine
    /// gives up on it. `None` restores the historical immediate 429.
    ///
    /// Resolved once at startup from `server.workdir_queue_wait_seconds`
    /// rather than read per request: the value decides how a run START
    /// behaves, and a start whose semantics could change under it mid-flight
    /// is the kind of thing an operator cannot reason about.
    pub workdir_queue_wait: Option<std::time::Duration>,
    /// WebAuthn ceremony state for passkeys: single-use challenges and the
    /// tokens a verified assertion mints. In memory only, like sessions.
    pub passkeys: Arc<crate::passkeys::PasskeyState>,
}

impl AppState {
    /// Pinned to a single project root (test harness / backward-compat).
    pub fn new(root: PathBuf) -> Self {
        let (events, _) = broadcast::channel(64);
        Self {
            root: Some(Arc::new(root)),
            events,
            auth: Arc::new(crate::auth::AuthState::disabled()),
            workdir_queue_wait: default_workdir_queue_wait(),
            passkeys: Arc::new(crate::passkeys::PasskeyState::default()),
        }
    }

    /// The global, machine-wide dashboard: no pinned root, projects resolved
    /// per request from the registry.
    pub fn new_global() -> Self {
        let (events, _) = broadcast::channel(64);
        Self {
            root: None,
            events,
            auth: Arc::new(crate::auth::AuthState::disabled()),
            workdir_queue_wait: default_workdir_queue_wait(),
            passkeys: Arc::new(crate::passkeys::PasskeyState::default()),
        }
    }

    /// The global dashboard with server-mode auth attached.
    pub fn new_global_with_auth(auth: Arc<crate::auth::AuthState>) -> Self {
        let (events, _) = broadcast::channel(64);
        Self {
            root: None,
            events,
            auth,
            workdir_queue_wait: default_workdir_queue_wait(),
            passkeys: Arc::new(crate::passkeys::PasskeyState::default()),
        }
    }

    /// Attaches an auth state to an existing one. The shape the tests use.
    pub fn with_auth(mut self, auth: Arc<crate::auth::AuthState>) -> Self {
        self.auth = auth;
        self
    }

    /// Applies the operator's workdir-queue setting. `None` turns queueing
    /// off, which is what `server.workdir_queue_wait_seconds: 0` asks for.
    pub fn with_workdir_queue_wait(mut self, wait: Option<std::time::Duration>) -> Self {
        self.workdir_queue_wait = wait;
        self
    }
}

/// The queue ceiling a state carries when nobody has configured one: the same
/// value a default `ServerConfig` resolves to, so the pinned-root harness and
/// a freshly installed dashboard behave alike.
fn default_workdir_queue_wait() -> Option<std::time::Duration> {
    apb_core::config::ServerConfig::default().workdir_queue_wait()
}

/// Lets an axum handler extract just the auth substate (`State<Arc<AuthState>>`)
/// instead of the whole `AppState`. This is what keeps `crate::auth` from
/// needing to import `AppState` back: the dependency only runs one way,
/// `state -> auth`, so the two modules do not cycle.
impl FromRef<AppState> for Arc<crate::auth::AuthState> {
    fn from_ref(state: &AppState) -> Self {
        state.auth.clone()
    }
}

// Run/playbook identifier: always a single name segment.
// Reject anything that could escape the directory or name one instead of a
// segment (`/`, `\`, `..`, a bare `.`, empty).
pub(crate) fn is_safe_id(id: &str) -> bool {
    !id.is_empty() && id != "." && !id.contains('/') && !id.contains('\\') && !id.contains("..")
}

/// Resolves the project root for a request: an explicit `?workspace=<id>` wins
/// (resolved through the registry, with identity binding); otherwise the
/// pinned root is used (test harness). The global server has no pinned root, so
/// omitting `workspace` there is a 400.
///
/// The error is a ready-to-return HTTP `Response` (the natural shape for a
/// request helper), so the large-Err lint does not apply here.
#[allow(clippy::result_large_err)]
pub(crate) fn resolve_root(state: &AppState, workspace: Option<&str>) -> Result<PathBuf, Response> {
    if let Some(ws) = workspace {
        if !is_safe_id(ws) {
            return Err((StatusCode::BAD_REQUEST, "invalid workspace").into_response());
        }
        return projects::resolve_root(ws).map_err(|e| match e {
            ProjectAccessError::Unknown(w) => {
                (StatusCode::NOT_FOUND, format!("workspace `{w}` not found")).into_response()
            }
            ProjectAccessError::Unreachable { workspace_id, path } => (
                StatusCode::GONE,
                format!("workspace `{workspace_id}` is unreachable (path `{path}`)"),
            )
                .into_response(),
        });
    }
    match &state.root {
        Some(r) => Ok(r.as_ref().clone()),
        None => Err((
            StatusCode::BAD_REQUEST,
            "missing required `workspace` query parameter",
        )
            .into_response()),
    }
}

/// Resolves a root for a profile operation. Global-scope profiles live in a
/// single shared store that ignores the project root, so any reachable root
/// works; project-scope profiles need the specific project via `workspace`.
#[allow(clippy::result_large_err)]
pub(crate) fn resolve_root_for_scope(
    state: &AppState,
    workspace: Option<&str>,
    scope: &str,
) -> Result<PathBuf, Response> {
    if scope == "global" {
        if let Some(r) = &state.root {
            return Ok(r.as_ref().clone());
        }
        // Global-scope operations (global profile store under <config_dir>,
        // global skills under ~/.agents/skills) are root-independent: the
        // callees never read this path. Prefer a real reachable project when
        // one exists (keeps behavior identical when projects are present), but
        // fall back to a throwaway existing dir so a machine with zero
        // registered projects can still manage global profiles/skills instead
        // of being locked out with a 409.
        return Ok(enumerate_workspaces(state)
            .into_iter()
            .next()
            .map(|(_, _, root)| root)
            .unwrap_or_else(std::env::temp_dir));
    }
    resolve_root(state, workspace)
}

/// The set of (workspace_id, project_name, root) to enumerate for aggregate
/// endpoints. A pinned root yields one anonymous entry (test harness); the
/// global server yields every reachable project from the registry.
pub(crate) fn enumerate_workspaces(state: &AppState) -> Vec<(String, String, PathBuf)> {
    match &state.root {
        Some(r) => vec![(String::new(), String::new(), r.as_ref().clone())],
        None => projects::list_reachable()
            .into_iter()
            .map(|e| (e.workspace_id, e.name, PathBuf::from(e.path)))
            .collect(),
    }
}

/// The workspaces a listing covers: every reachable one by default, or exactly
/// the one `?workspace=<id>` names (an unknown id is a 404 through
/// [`resolve_root`], like the detail endpoints). Each row is
/// `(workspace_id, project name, root)`.
///
/// The project name comes from the registry when the requested workspace is
/// one of the enumerated ones; a pinned-root harness has no name to give,
/// exactly as in the aggregate. Matched on the workspace id, never on the
/// path: `resolve_root` canonicalizes and the registry stores the path as it
/// was registered, so on any symlinked root (every macOS `/var` temp dir, for
/// one) a path comparison would silently drop the name.
#[allow(clippy::result_large_err)]
pub(crate) fn selected_workspaces(
    state: &AppState,
    workspace: Option<&str>,
) -> Result<Vec<(String, String, PathBuf)>, Response> {
    let Some(ws) = workspace else {
        return Ok(enumerate_workspaces(state));
    };
    let root = resolve_root(state, Some(ws))?;
    let project = enumerate_workspaces(state)
        .into_iter()
        .find(|(wid, _, _)| wid == ws)
        .map(|(_, name, _)| name)
        .unwrap_or_default();
    Ok(vec![(ws.to_string(), project, root)])
}

/// Finds which project owns a given run, by locating `.apb/runs/<run_id>`
/// among the enumerated workspaces. Used where the caller cannot pass a
/// workspace (external webhooks).
pub(crate) fn find_run_root(state: &AppState, run_id: &str) -> Option<PathBuf> {
    enumerate_workspaces(state)
        .into_iter()
        .map(|(_, _, root)| root)
        .find(|root| root.join(".apb/runs").join(run_id).is_dir())
}

pub(crate) fn versioning_error(e: VersioningError) -> Response {
    match e {
        VersioningError::NotFound(what) => (StatusCode::NOT_FOUND, what).into_response(),
        VersioningError::Validation(issues) => {
            let codes: Vec<&str> = issues.iter().map(|i| i.code).collect();
            let views: Vec<apb_core::validate::IssueView> = issues.iter().map(Into::into).collect();
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "validation", "codes": codes, "issues": views })),
            )
                .into_response()
        }
        VersioningError::Schema(msg) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "schema", "message": msg })),
        )
            .into_response(),
        VersioningError::Conflict(msg) => (StatusCode::CONFLICT, msg).into_response(),
        VersioningError::CurrentMoved { detail, .. } => {
            (StatusCode::CONFLICT, detail).into_response()
        }
        VersioningError::Frozen(what) => (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": "frozen", "playbook": what })),
        )
            .into_response(),
        VersioningError::Launch(e) => {
            use apb_core::launch::floor::FloorError;
            let mut body = serde_json::json!({ "error": e.code(), "message": e.to_string() });
            // A lowering names both levels, so the editor can ask the person
            // to confirm exactly this one and send it back.
            if let FloorError::Loosened {
                declared, floor, ..
            }
            | FloorError::LoweringUnconfirmed {
                declared, floor, ..
            }
            | FloorError::LoweringNeedsTerminal {
                declared, floor, ..
            } = &e
            {
                body["declared"] = serde_json::json!(declared);
                body["floor"] = serde_json::json!(floor);
            }
            (StatusCode::CONFLICT, Json(body)).into_response()
        }
        VersioningError::Io(e) => {
            (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
        }
    }
}

/// Query param carrying the target project for a project-specific request.
#[derive(Deserialize, Default)]
pub(crate) struct WorkspaceQuery {
    pub(crate) workspace: Option<String>,
}

/// The status a tool-layer refusal answers with: 404 for what is not
/// there, 409 for a conflict (a run step, a live run, a stale state), 403
/// for a channel that may not take it, 422 for anything else the tool
/// refused.
pub(crate) fn tool_refusal(e: apb_mcp::tools::ToolError) -> Response {
    use apb_mcp::tools::ToolError;
    match e {
        ToolError::NotFound(what) => (StatusCode::NOT_FOUND, what).into_response(),
        ToolError::Conflict(what) => (StatusCode::CONFLICT, what).into_response(),
        ToolError::Engine(what) => (StatusCode::UNPROCESSABLE_ENTITY, what).into_response(),
        e @ ToolError::Refused { .. } => (StatusCode::FORBIDDEN, e.to_string()).into_response(),
    }
}

/// Runs `work` on the project the request names, off the runtime, and
/// answers its value as JSON. `id` (a playbook or run id) must be a safe
/// path segment, else 404.
pub(crate) async fn answer<T, F>(
    state: &AppState,
    id: &str,
    workspace: Option<&str>,
    work: F,
) -> Response
where
    T: serde::Serialize + Send + 'static,
    F: FnOnce(PathBuf) -> Result<T, apb_mcp::tools::ToolError> + Send + 'static,
{
    if !is_safe_id(id) {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    let root = match resolve_root(state, workspace) {
        Ok(r) => r,
        Err(e) => return e,
    };
    match tokio::task::spawn_blocking(move || work(root)).await {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => tool_refusal(e),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// Headers a proxy, a load balancer or a tunnel service adds.
pub(crate) const FORWARDING_HEADERS: [&str; 8] = [
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-real-ip",
    "via",
    "cf-connecting-ip",
    "true-client-ip",
];

/// Whether an authority (`Host`, or an `Origin` without its scheme) names
/// this machine's loopback interface: `localhost`, a loopback address, on
/// any port.
pub(crate) fn loopback_authority(authority: &str) -> bool {
    let a = authority.trim().to_ascii_lowercase();
    let name = match a.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => a.rsplit_once(':').map_or(a.as_str(), |(n, _)| n),
    };
    let name = name.trim_end_matches('.');
    name == "localhost"
        || name
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.to_canonical().is_loopback())
}

/// Whether the request came straight from this machine (the route layers
/// of history discovery and the catalog refresh): a loopback peer
/// that is not a trusted proxy, no forwarding header, and a loopback
/// `Host` (and `Origin`, when sent).
pub(crate) fn local_client(ctx: &crate::auth::ClientCtx, headers: &axum::http::HeaderMap) -> bool {
    let text = |name| headers.get(name).and_then(|v| v.to_str().ok());
    let origin_ok = match headers.get(axum::http::header::ORIGIN) {
        None => true,
        Some(v) => v
            .to_str()
            .ok()
            .and_then(|o| o.split_once("://"))
            .is_some_and(|(_, authority)| loopback_authority(authority)),
    };
    ctx.ip.to_canonical().is_loopback()
        && !ctx.via_proxy
        && !FORWARDING_HEADERS.iter().any(|h| headers.contains_key(*h))
        && text(axum::http::header::HOST).is_some_and(loopback_authority)
        && origin_ok
}
