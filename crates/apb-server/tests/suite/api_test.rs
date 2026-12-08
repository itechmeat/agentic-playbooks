use apb_server::{AppState, build_router};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use std::fs;
use tower::ServiceExt;

const VALID: &str = include_str!("../../../apb-core/tests/fixtures/valid.yaml");

fn seed() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    apb_core::registry::init_project(dir.path()).unwrap();
    let vdir = dir.path().join(".apb/playbooks/implement-task/1.0.0");
    fs::create_dir_all(&vdir).unwrap();
    fs::write(vdir.join("playbook.yaml"), VALID).unwrap();
    fs::write(
        dir.path().join(".apb/playbooks/implement-task/current"),
        "1.0.0",
    )
    .unwrap();
    fs::create_dir_all(dir.path().join(".apb/profiles/architect")).unwrap();
    dir
}

async fn get_json(app: axum::Router, uri: &str) -> (StatusCode, serde_json::Value) {
    let res = app
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json)
}

async fn json_request(
    app: axum::Router,
    method: &str,
    uri: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json)
}

#[tokio::test]
async fn health_ok() {
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let (status, json) = get_json(app, "/api/health").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["status"], "ok");
}

#[tokio::test]
async fn playbooks_list() {
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let (status, json) = get_json(app, "/api/playbooks").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json[0]["id"], "implement-task");
    assert_eq!(json[0]["current"], "1.0.0");
}

#[tokio::test]
async fn playbook_detail_includes_model_and_validation() {
    // The global profile store is read too: keep the real one out.
    let _cfg = crate::common::config_sandbox().await;
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let (status, json) = get_json(app, "/api/playbooks/implement-task").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["version"], "1.0.0");
    assert_eq!(json["playbook"]["nodes"][0]["type"], "start");
    assert!(json["yaml"].as_str().unwrap().contains("implement-task"));
    // The playbook declares no effects, yet its agent and script nodes may
    // write files: the detail carries the effective set the run policy uses.
    assert!(
        json["playbook"]["effects"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
    let effective: Vec<&str> = json["effective_effects"]
        .as_array()
        .expect("effective_effects")
        .iter()
        .map(|e| e.as_str().unwrap())
        .collect();
    assert!(effective.contains(&"fs_write"), "{effective:?}");
    // No node declares effects of its own, so nothing is merely assumed.
    assert_eq!(json["assumed_effects"], serde_json::json!([]));
    // The seed's `architect` directory holds no profile and the `lint`
    // script was never added: shown as warnings (V91, V92), since the editor
    // saves the YAML first and the profile or the scripts may follow.
    let found: Vec<(&str, &str)> = json["validation"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| matches!(i["code"].as_str(), Some("V91" | "V92")))
        .map(|i| (i["code"].as_str().unwrap(), i["severity"].as_str().unwrap()))
        .collect();
    assert_eq!(
        found,
        vec![("V91", "warning"), ("V92", "warning")],
        "{json}"
    );
    // Every issue carries its edges, and the detail the address of every
    // edge of the shown definition.
    assert!(
        json["validation"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["edges"].is_array()),
        "{json}"
    );
    let addresses = json["edge_addresses"].as_array().expect("edge_addresses");
    assert_eq!(
        addresses.len(),
        json["playbook"]["edges"].as_array().unwrap().len()
    );
    assert_eq!(addresses[0]["rendered"], "e:start>plan#1");
}

/// The detail carries the diagram rendered from the YAML just loaded; the
/// `playbook.mmd` beside the version is never read back, so a hand-edited
/// file on disk is ignored.
#[tokio::test]
async fn the_playbook_detail_carries_the_diagram() {
    let _cfg = crate::common::config_sandbox().await;
    let dir = seed();
    let edited = "flowchart TD\n  n0[\"hand edited, never read back\"]\n";
    fs::write(
        dir.path()
            .join(".apb/playbooks/implement-task/1.0.0/playbook.mmd"),
        edited,
    )
    .unwrap();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let (status, json) = get_json(app, "/api/playbooks/implement-task").await;
    assert_eq!(status, StatusCode::OK);
    let playbook = apb_core::schema::Playbook::from_yaml(VALID).unwrap();
    let want = apb_core::diagram::mermaid(&playbook, &apb_core::scope::digest_str(VALID));
    assert_eq!(json["diagram"].as_str(), Some(want.as_str()), "{json}");
}

#[tokio::test]
async fn unknown_playbook_404() {
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let (status, _) = get_json(app, "/api/playbooks/ghost").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn playbook_id_path_traversal_is_rejected() {
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let (status, _) = get_json(app.clone(), "/api/playbooks/..%2F..%2Fetc").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get_json(app, "/api/playbooks/%2Fetc%2Fpasswd").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn playbook_version_path_traversal_is_rejected() {
    let dir = seed();
    // A marker file outside the playbook directory - if traversal succeeds,
    // its content will leak into the response via the `layout` field.
    fs::write(dir.path().join("secret.yaml"), "leaked: true\n").unwrap();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let (status, _) = get_json(
        app.clone(),
        "/api/playbooks/implement-task?version=..%2F..%2F..%2Fsecret",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let res = app
        .oneshot(
            Request::get("/api/playbooks/implement-task?version=..%2F..%2F..%2Fsecret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&bytes);
    assert!(
        !body.contains("leaked"),
        "response leaked file contents: {body}"
    );
}

#[tokio::test]
async fn run_report_returns_seeded_text() {
    let dir = seed();
    let run_dir = dir.path().join(".apb/runs/run-1/supervisor");
    fs::create_dir_all(&run_dir).unwrap();
    fs::write(
        run_dir.join("report.md"),
        "# Supervisor report\n\nall good\n",
    )
    .unwrap();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let (status, json) = get_json(app, "/api/runs/run-1/report").await;
    assert_eq!(status, StatusCode::OK);
    assert!(json["report"].as_str().unwrap().contains("all good"));
}

#[tokio::test]
async fn run_report_unknown_run_404() {
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let (status, _) = get_json(app, "/api/runs/ghost/report").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn run_report_path_traversal_is_rejected() {
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let (status, _) = get_json(app, "/api/runs/..%2F..%2Fetc/report").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// F26: `<config_dir>/serve.lock` names the one dashboard serving a config
/// dir. A second dashboard (another port) must not take it over from a live
/// one, and no dashboard may delete a lock it does not own; a lock left by a
/// dead process is replaced.
#[cfg(unix)]
#[test]
fn global_lock_is_owned_by_one_live_dashboard() {
    use apb_server::lock::{GlobalLock, LockError};
    let cfg = tempfile::tempdir().unwrap();
    let path = cfg.path().join("serve.lock");
    // Another dashboard: ONE live process whose argv[0] is `apb` (what the
    // liveness probe reads), with null stdio. A shell (`sh -c 'sleep; :'`)
    // would fork `sleep`, which killing the shell orphans with the test's
    // stdout and stderr (a nextest LEAK).
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    struct Reap(std::process::Child);
    impl Drop for Reap {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut other = Reap(
        std::process::Command::new("sleep")
            .arg0("apb")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let theirs = format!(
        r#"{{"port":7321,"pid":{},"root_fingerprint":"x","instance_id":"theirs"}}"#,
        other.0.id()
    );
    fs::write(&path, &theirs).unwrap();

    let refused = GlobalLock::acquire(cfg.path(), 7400);
    assert!(
        matches!(refused, Err(LockError::Held { port: 7321, .. })),
        "a live dashboard's lock must be refused"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), theirs, "left untouched");

    // Once that process is gone its lock is stale and is replaced.
    other.0.kill().unwrap();
    other.0.wait().unwrap();
    let ours = GlobalLock::acquire(cfg.path(), 7400).expect("stale lock replaced");
    assert!(fs::read_to_string(&path).unwrap().contains("7400"));
    // Someone else's lock in its place is not ours to delete.
    fs::write(&path, &theirs).unwrap();
    drop(ours);
    assert!(path.exists(), "a lock the dashboard does not own is kept");

    fs::remove_file(&path).unwrap();
    let ours = GlobalLock::acquire(cfg.path(), 7400).unwrap();
    drop(ours);
    assert!(!path.exists(), "the owner removes its own lock");
}

#[tokio::test]
async fn post_playbook_creates_then_get_finds_it() {
    let _cfg = crate::common::config_sandbox().await;
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let yaml = VALID.replace("id: implement-task", "id: brand-new");
    let (status, json) = json_request(
        app.clone(),
        "POST",
        "/api/playbooks",
        serde_json::json!({ "id": "brand-new", "yaml": yaml }),
    )
    .await;
    assert!(
        status == StatusCode::CREATED || status == StatusCode::OK,
        "status={status}"
    );
    assert_eq!(json["id"], "brand-new");
    assert_eq!(json["version"], "1.0.0");

    let (status, json) = get_json(app, "/api/playbooks/brand-new").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["version"], "1.0.0");
}

#[tokio::test]
async fn put_playbook_creates_new_minor_version() {
    let _cfg = crate::common::config_sandbox().await;
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let yaml = VALID.replace("name: Implement Task", "name: Implement Task v2");
    let (status, json) = json_request(
        app.clone(),
        "PUT",
        "/api/playbooks/implement-task",
        serde_json::json!({ "yaml": yaml }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["id"], "implement-task");
    assert_eq!(json["version"], "1.1.0");

    let (status, json) = get_json(app, "/api/playbooks/implement-task").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["version"], "1.1.0");
}

/// The dashboard's trash round trip over HTTP: a deleted playbook is listed
/// with its deletion time, restores with a 200, and a restore after the id was
/// taken again is a 409 whose body says why (the Trash view shows it as is).
#[tokio::test]
async fn trash_lists_restores_and_reports_a_conflict() {
    let _cfg = crate::common::config_sandbox().await;
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let (status, _) = json_request(
        app.clone(),
        "DELETE",
        "/api/playbooks/implement-task",
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = get_json(app.clone(), "/api/playbooks/implement-task").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, trash) = get_json(app.clone(), "/api/trash").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(trash[0]["id"], "implement-task");
    assert_eq!(trash[0]["versions"], serde_json::json!(["1.0.0"]));
    assert_eq!(trash[0]["conflict"], false);
    assert!(trash[0]["deleted_at_ms"].as_u64().unwrap() > 0);
    let name = trash[0]["name"].as_str().unwrap().to_string();

    let (status, restored) = json_request(
        app.clone(),
        "POST",
        &format!("/api/trash/{name}/restore"),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(restored["id"], "implement-task");
    let (status, _) = get_json(app.clone(), "/api/playbooks/implement-task").await;
    assert_eq!(status, StatusCode::OK);
    let (_, trash) = get_json(app.clone(), "/api/trash").await;
    assert_eq!(trash, serde_json::json!([]));

    // Deleted again, and a new playbook takes the id.
    json_request(
        app.clone(),
        "DELETE",
        "/api/playbooks/implement-task",
        serde_json::json!({}),
    )
    .await;
    let (status, _) = json_request(
        app.clone(),
        "POST",
        "/api/playbooks",
        serde_json::json!({ "id": "implement-task", "yaml": VALID }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (_, trash) = get_json(app.clone(), "/api/trash").await;
    assert_eq!(trash[0]["conflict"], true);
    let res = app
        .oneshot(
            Request::post("/api/trash/implement-task/restore")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&body);
    assert!(body.contains("exists again"), "{body}");
}

#[tokio::test]
async fn get_playbook_diff_between_versions() {
    let _cfg = crate::common::config_sandbox().await;
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let yaml = VALID
        .replace(
            "Write a plan: {{params.task}}",
            "Write a detailed plan: {{params.task}}",
        )
        .replace(
            "  - { from: fix, to: lint }",
            "  - { from: fix, to: check }",
        );
    let (status, _) = json_request(
        app.clone(),
        "PUT",
        "/api/playbooks/implement-task",
        serde_json::json!({ "yaml": yaml }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, json) = get_json(
        app,
        "/api/playbooks/implement-task/diff?from=1.0.0&to=1.1.0",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        json["nodes_changed"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("plan"))
    );
    assert!(!json["yaml_diff"].as_str().unwrap().is_empty());
}

#[tokio::test]
async fn put_layout_saves_canvas_layout() {
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let (status, _) = json_request(
        app.clone(),
        "PUT",
        "/api/playbooks/implement-task/layout?version=1.0.0",
        serde_json::json!({ "layout": "nodes:\n  - { id: plan, x: 11, y: 22 }\n" }),
    )
    .await;
    assert!(
        status == StatusCode::NO_CONTENT || status == StatusCode::OK,
        "status={status}"
    );

    let (status, json) = get_json(app, "/api/playbooks/implement-task?version=1.0.0").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["layout"]["nodes"][0]["x"], 11);
}

#[tokio::test]
async fn post_playbook_invalid_yaml_is_400() {
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let invalid = VALID.replace(
        "  - id: plan",
        "  - id: start2\n    type: start\n    title: Second start\n  - id: plan",
    );
    let (status, json) = json_request(
        app,
        "POST",
        "/api/playbooks",
        serde_json::json!({ "id": "implement-task", "yaml": invalid }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body = json.to_string();
    assert!(
        body.contains("V03"),
        "expected validation codes in body: {body}"
    );
}

/// A refused save keeps its `codes` and carries every issue, with the
/// addresses of the edges it is about.
#[tokio::test]
async fn a_refused_save_names_the_edges_of_its_issues() {
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let invalid = VALID.replace(
        "  - { from: fix, to: lint }",
        "  - { from: fix, to: lint }\n  - { from: fix, to: nowhere }",
    );
    let (status, json) = json_request(
        app,
        "POST",
        "/api/playbooks",
        serde_json::json!({ "id": "implement-task", "yaml": invalid }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json["error"], "validation", "{json}");
    assert!(
        json["codes"].as_array().unwrap().iter().any(|c| c == "V06"),
        "{json}"
    );
    let v06 = json["issues"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["code"] == "V06")
        .unwrap_or_else(|| panic!("no V06 issue: {json}"));
    assert_eq!(v06["node"], "nowhere");
    assert_eq!(v06["severity"], "error");
    assert_eq!(v06["edges"], serde_json::json!(["e:fix>nowhere#1"]));
}

#[tokio::test]
async fn get_versions_returns_provenance() {
    let dir = seed();
    let patch = apb_core::versioning::create_patch_version(
        dir.path(),
        "implement-task",
        "1.0.0",
        VALID,
        "run-x",
        "improvement",
    )
    .unwrap();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let (status, json) = get_json(app, "/api/playbooks/implement-task/versions").await;
    assert_eq!(status, StatusCode::OK);
    let arr = json.as_array().unwrap();
    let base = arr.iter().find(|v| v["version"] == "1.0.0").unwrap();
    assert_eq!(base["is_current"], true);
    let patched = arr
        .iter()
        .find(|v| v["version"] == serde_json::json!(patch))
        .unwrap();
    assert_eq!(patched["is_current"], false);
    assert_eq!(patched["provenance"]["classification"], "improvement");
    assert_eq!(patched["provenance"]["run_id"], "run-x");
}

#[tokio::test]
async fn post_promote_moves_current() {
    let dir = seed();
    let patch = apb_core::versioning::create_patch_version(
        dir.path(),
        "implement-task",
        "1.0.0",
        VALID,
        "run-x",
        "improvement",
    )
    .unwrap();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let (status, json) = json_request(
        app.clone(),
        "POST",
        &format!("/api/playbooks/implement-task/versions/{patch}/promote"),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["promoted"], serde_json::json!(patch));

    let (status, json) = get_json(app, "/api/playbooks/implement-task/versions").await;
    assert_eq!(status, StatusCode::OK);
    let patched = json
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["version"] == serde_json::json!(patch))
        .unwrap()
        .clone();
    assert_eq!(patched["is_current"], true);
}

#[tokio::test]
async fn promote_unknown_version_404() {
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let (status, _) = json_request(
        app,
        "POST",
        "/api/playbooks/implement-task/versions/9.9.9/promote",
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn versions_endpoint_rejects_path_traversal() {
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let (status, _) = get_json(app, "/api/playbooks/..%2F..%2Fetc/versions").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn write_endpoints_reject_path_traversal() {
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let (status, _) = json_request(
        app.clone(),
        "POST",
        "/api/playbooks",
        serde_json::json!({ "id": "../evil", "yaml": VALID }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = json_request(
        app,
        "PUT",
        "/api/playbooks/..%2Fevil",
        serde_json::json!({ "yaml": VALID }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A save through the dashboard editor follows the one save rule
/// (`save_definition`): the saved digest is approved, exactly as a save
/// through MCP `playbook_update` is, so the edited playbook stays trusted for
/// MCP runs and the catalog. It used to drop trust.
#[tokio::test]
async fn put_playbook_approves_the_saved_digest() {
    let _cfg = crate::common::config_sandbox().await;
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let yaml = VALID.replace("name: Implement Task", "name: Implement Task v2");
    let (status, json) = json_request(
        app,
        "PUT",
        "/api/playbooks/implement-task",
        serde_json::json!({ "yaml": yaml }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let version = json["version"].as_str().unwrap();
    let saved = fs::read_to_string(
        dir.path()
            .join(".apb/playbooks/implement-task")
            .join(version)
            .join("playbook.yaml"),
    )
    .unwrap();
    assert!(
        apb_core::trust::TrustStore::load().is_approved(&apb_core::scope::digest_str(&saved)),
        "the dashboard save must approve the digest it wrote"
    );
}

// --- HTTP caching and build identity (issue #139 F8) ------------------------

async fn raw_get(app: axum::Router, uri: &str) -> axum::response::Response {
    app.oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap()
}

fn header<'a>(res: &'a axum::response::Response, name: &str) -> Option<&'a str> {
    res.headers().get(name).and_then(|v| v.to_str().ok())
}

/// An unknown API route or asset is a real 404, never the SPA shell with a
/// 200: an old bundle calling a removed endpoint must see an error, not HTML
/// it then fails to parse as JSON, and a lazy chunk that no longer exists
/// must not be answered with HTML as JavaScript.
#[tokio::test]
async fn unknown_api_routes_and_assets_are_404() {
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    for uri in ["/api/nope", "/api/playbooks/x/nope", "/assets/nope.js"] {
        let res = raw_get(app.clone(), uri).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{uri}");
    }
}

/// The shell is revalidated on every load, hashed assets are cached for
/// good, the API is never served from cache, and every response names the
/// build that served it. The shell carries the same build id, so a tab can
/// tell when the server it talks to was rebuilt under it.
#[tokio::test]
async fn cache_policy_and_build_identity() {
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));

    let health = raw_get(app.clone(), "/api/health").await;
    assert_eq!(header(&health, "cache-control"), Some("no-cache"));
    let served_by = header(&health, "x-apb-build")
        .expect("build header")
        .to_string();
    let bytes = health.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["build_id"], served_by.as_str());

    let shell = raw_get(app.clone(), "/").await;
    assert_eq!(shell.status(), StatusCode::OK);
    assert_eq!(header(&shell, "cache-control"), Some("no-cache"));
    let html = String::from_utf8(
        shell
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(
        html.contains(&format!(r#"<meta name="apb-build" content="{served_by}">"#)),
        "the shell names its build: {html}"
    );

    let asset = html
        .split('"')
        .find(|s| s.starts_with("/assets/") && s.ends_with(".js"))
        .expect("the shell references a hashed script")
        .to_string();
    let res = raw_get(app, &asset).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        header(&res, "cache-control"),
        Some("public, max-age=31536000, immutable")
    );
}

/// The dashboard shell (at `/` and at any client route) carries a
/// Content-Security-Policy that only runs the server's own scripts: no inline
/// script, no eval, no plugins, no foreign base URL, no framing. Style
/// elements need this load's nonce, which the shell hands to the page and
/// which differs per load; style attributes are refused except the empty one.
/// The shell itself has no inline script, so the policy is one the build meets.
#[tokio::test]
async fn the_shell_carries_a_strict_content_security_policy() {
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let mut nonces = Vec::new();
    for uri in ["/", "/runs/some-run", "/"] {
        let res = raw_get(app.clone(), uri).await;
        assert_eq!(res.status(), StatusCode::OK, "{uri}");
        let csp = header(&res, "content-security-policy")
            .unwrap_or_else(|| panic!("{uri}: no content-security-policy"))
            .to_string();
        let directive = |name: &str| -> Vec<String> {
            csp.split(';')
                .map(str::trim)
                .find_map(|d| d.strip_prefix(name).filter(|r| r.starts_with(' ')))
                .map(|r| r.split_whitespace().map(str::to_string).collect())
                .unwrap_or_default()
        };
        assert_eq!(directive("default-src"), ["'self'"], "{uri}: {csp}");
        assert_eq!(directive("script-src"), ["'self'"], "{uri}: {csp}");
        assert_eq!(directive("object-src"), ["'none'"], "{uri}: {csp}");
        assert_eq!(directive("base-uri"), ["'none'"], "{uri}: {csp}");
        assert_eq!(directive("frame-ancestors"), ["'none'"], "{uri}: {csp}");
        assert_eq!(directive("font-src"), ["'self'"], "{uri}: {csp}");
        assert!(!csp.contains("unsafe-eval"), "{uri}: {csp}");
        assert!(!csp.contains("'unsafe-inline'"), "{uri}: {csp}");
        // The only style attribute admitted is the empty one (its SHA-256).
        assert_eq!(
            directive("style-src-attr"),
            [
                "'unsafe-hashes'",
                "'sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU='"
            ],
            "{uri}: {csp}"
        );

        let html = String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec())
            .unwrap();
        for tag in html.split("<script").skip(1) {
            let open = tag.split('>').next().unwrap_or_default();
            assert!(
                open.contains(" src="),
                "{uri}: inline script in the shell: {tag}"
            );
        }
        let nonce = html
            .split(r#"<meta name="csp-nonce" content=""#)
            .nth(1)
            .and_then(|r| r.split('"').next())
            .unwrap_or_else(|| panic!("{uri}: no csp-nonce meta"))
            .to_string();
        assert!(nonce.len() >= 22, "{uri}: nonce too short: {nonce}");
        assert_eq!(
            directive("style-src"),
            ["'self'".to_string(), format!("'nonce-{nonce}'")],
            "{uri}: {csp}"
        );
        nonces.push(nonce);
    }
    nonces.sort();
    nonces.dedup();
    assert_eq!(nonces.len(), 3, "a nonce is never reused: {nonces:?}");
}

/// Every font the shell's style sheets name is a file the server serves:
/// `font-src 'self'` admits nothing else, so an inlined `data:` font would
/// be blocked and logged in the console on every load.
#[tokio::test]
async fn the_shell_loads_its_fonts_from_the_server() {
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let res = raw_get(app.clone(), "/").await;
    let html =
        String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    let sheets: Vec<String> = html
        .split("<link")
        .skip(1)
        .filter_map(|t| t.split('>').next())
        .filter(|t| t.contains("stylesheet"))
        .filter_map(|t| {
            t.split("href=\"")
                .nth(1)?
                .split('"')
                .next()
                .map(str::to_string)
        })
        .collect();
    assert!(!sheets.is_empty(), "the shell links a style sheet: {html}");
    let mut fonts = 0;
    for sheet in &sheets {
        let res = raw_get(app.clone(), sheet).await;
        assert_eq!(res.status(), StatusCode::OK, "{sheet}");
        let css = String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec())
            .unwrap();
        for face in css.split("@font-face").skip(1) {
            let face = face.split('}').next().unwrap_or_default();
            for url in face.split("url(").skip(1) {
                let url = url
                    .split(')')
                    .next()
                    .unwrap_or_default()
                    .trim_matches(|c| c == '"' || c == '\'');
                assert!(!url.starts_with("data:"), "{sheet}: an inlined font");
                // Relative to the sheet, which lives in `assets/`.
                let path = match url.strip_prefix("./") {
                    Some(rest) => format!("/assets/{rest}"),
                    None if url.starts_with('/') => url.to_string(),
                    None => format!("/assets/{url}"),
                };
                let res = raw_get(app.clone(), &path).await;
                assert_eq!(res.status(), StatusCode::OK, "{sheet}: {path}");
                assert_eq!(
                    header(&res, "content-type"),
                    Some("font/woff2"),
                    "{sheet}: {path}"
                );
                fonts += 1;
            }
        }
    }
    assert!(fonts > 0, "the dashboard names its fonts: {sheets:?}");
}

/// The dashboard's Trust view over HTTP: the listing shows every approval, a
/// revoke by id removes all of that id's approvals of the kind and returns
/// them, and a target that matches nothing is a 404.
#[tokio::test]
async fn trust_lists_and_revokes() {
    use apb_core::trust::{Kind, OriginKind, TrustStore};
    let _cfg = crate::common::config_sandbox().await;
    let mut store = TrustStore::load();
    for (digest, id, kind) in [
        ("sha256:t1", "demo", Kind::Playbook),
        ("sha256:t2", "demo", Kind::Playbook),
        ("sha256:t3", "demo", Kind::ProfileBundle),
    ] {
        store
            .approve_kind(digest, id, kind, OriginKind::LocallyApproved)
            .unwrap();
    }
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));

    let (status, listed) = get_json(app.clone(), "/api/trust").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed.as_array().unwrap().len(), 3, "{listed}");

    let (status, out) = json_request(
        app.clone(),
        "POST",
        "/api/trust/revoke",
        serde_json::json!({ "target": "demo", "kind": "playbook" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(out["revoked"].as_array().unwrap().len(), 2, "{out}");
    let (_, listed) = get_json(app.clone(), "/api/trust").await;
    assert_eq!(listed[0]["kind"], "profile_bundle", "{listed}");
    assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");

    let (status, _) = json_request(
        app,
        "POST",
        "/api/trust/revoke",
        serde_json::json!({ "target": "sha256:t1" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A watched playbook's entry carries its health (routine health D2); a
/// playbook without a block carries none.
#[tokio::test]
async fn the_playbook_list_carries_health() {
    let _cfg = crate::common::config_sandbox().await;
    let dir = seed();
    let root = dir.path();
    let vdir = root.join(".apb/playbooks/routine/1.0.0");
    fs::create_dir_all(&vdir).unwrap();
    fs::write(
        vdir.join("playbook.yaml"),
        "schema: 2\nid: routine\nname: routine\nversion: 1.0.0\nhealth:\n  consecutive_failures: 2\n  on_trip: hold\nnodes:\n  - { id: start, type: start }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: done }\n",
    )
    .unwrap();
    fs::write(root.join(".apb/playbooks/routine/current"), "1.0.0").unwrap();
    apb_core::run_origin::ensure_key().unwrap();
    apb_core::signed_store::transact(
        root,
        apb_core::scope::Scope::Project,
        "routine",
        apb_core::signed_store::Unsigned::Refuse,
        |h: &mut apb_engine::health::state::HealthFile| {
            h.first_seen_ms = 1;
            h.hold = Some(apb_engine::health::state::Hold {
                since_ms: 1,
                rule: "consecutive_failures".into(),
                detail: "2 failed in a row".into(),
            });
            Ok::<_, apb_core::signed_store::StoreError>(((), true))
        },
    )
    .unwrap();
    let app = build_router(AppState::new(root.to_path_buf()));
    let (status, json) = get_json(app, "/api/playbooks").await;
    assert_eq!(status, StatusCode::OK);
    let entry = |id: &str| {
        json.as_array()
            .unwrap()
            .iter()
            .find(|e| e["id"] == id)
            .cloned()
            .unwrap()
    };
    assert_eq!(entry("routine")["health"]["status"], "held");
    assert!(entry("implement-task").get("health").is_none());
}

// --- Global playbooks in the dashboard (scope on the list and the detail) ---

/// Registers `root` in the projects registry and returns its workspace id.
fn register_workspace(root: &std::path::Path) -> String {
    apb_core::projects::touch(root);
    fs::read_to_string(root.join(".apb/workspace.local"))
        .expect("workspace.local written by registration")
        .trim()
        .to_string()
}

/// Writes the global playbook `id` (schema 2, version 1.0.0, `current`)
/// into the sandbox config dir `cfg`.
fn seed_global_playbook(cfg: &std::path::Path, id: &str, yaml: &str) {
    let vdir = cfg.join("playbooks").join(id).join("1.0.0");
    fs::create_dir_all(&vdir).unwrap();
    fs::write(vdir.join("playbook.yaml"), yaml).unwrap();
    fs::write(cfg.join("playbooks").join(id).join("current"), "1.0.0").unwrap();
}

const GLOBAL_DUP: &str = r#"
schema: 2
id: dup
name: Global Dup
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: note, type: prompt, prompt: "hi" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: note }
  - { from: note, to: done }
"#;

/// Two registered projects and one global playbook: the list carries the
/// global one exactly once, tagged `scope: global` with no workspace, and
/// every project entry is `scope: project`.
#[tokio::test]
async fn the_playbook_list_carries_global_playbooks() {
    let cfg = crate::common::config_sandbox().await;
    let _ci = crate::common::EnvVar::unset("CI");
    let _noreg = crate::common::EnvVar::unset("APB_NO_REGISTRY");
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    for d in [&a, &b] {
        apb_core::registry::init_project(d.path()).unwrap();
        let vdir = d.path().join(".apb/playbooks/implement-task/1.0.0");
        fs::create_dir_all(&vdir).unwrap();
        fs::write(vdir.join("playbook.yaml"), VALID).unwrap();
        fs::write(
            d.path().join(".apb/playbooks/implement-task/current"),
            "1.0.0",
        )
        .unwrap();
        register_workspace(d.path());
    }
    seed_global_playbook(cfg.path(), "dup", GLOBAL_DUP);

    let app = build_router(AppState::new_global());
    let (status, json) = get_json(app, "/api/playbooks").await;
    assert_eq!(status, StatusCode::OK);
    let rows = json.as_array().unwrap();
    let global: Vec<&serde_json::Value> = rows.iter().filter(|r| r["id"] == "dup").collect();
    assert_eq!(
        global.len(),
        1,
        "the global playbook is listed once: {json}"
    );
    assert_eq!(global[0]["scope"], "global");
    assert_eq!(global[0]["workspace_id"], "");
    for row in rows.iter().filter(|r| r["id"] != "dup") {
        assert_eq!(row["scope"], "project", "{row}");
    }
}

/// A global playbook whose agent node binds `profile: { name: x, scope:
/// project }` is validated as a global definition: V14.
#[tokio::test]
async fn a_global_playbook_detail_validates_as_global() {
    let cfg = crate::common::config_sandbox().await;
    let yaml = r#"
schema: 2
id: withprofile
name: With Profile
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: work, type: agent_task, prompt: "hi", profile: { name: x, scope: project } }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: work }
  - { from: work, to: done }
"#;
    seed_global_playbook(cfg.path(), "withprofile", yaml);
    let app = build_router(AppState::new_global());
    let (status, json) = get_json(app, "/api/playbooks/withprofile?scope=global").await;
    assert_eq!(status, StatusCode::OK);
    let issues = json["validation"].as_array().unwrap();
    assert!(
        issues
            .iter()
            .any(|i| i["code"] == "V14" && i["severity"] == "error"),
        "V14 in validation: {json}"
    );
}

/// A global detail needs no workspace: on a server without a pinned root,
/// `GET /api/playbooks/<id>?scope=global` answers 200.
#[tokio::test]
async fn a_global_detail_needs_no_workspace() {
    let cfg = crate::common::config_sandbox().await;
    seed_global_playbook(cfg.path(), "dup", GLOBAL_DUP);
    let app = build_router(AppState::new_global());
    let (status, json) = get_json(app, "/api/playbooks/dup?scope=global").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["scope"], "global");
}

/// Both scopes hold `dup` with different names: `scope=global` answers the
/// global name, no scope the project one.
#[tokio::test]
async fn a_global_detail_is_not_the_project_playbook() {
    let cfg = crate::common::config_sandbox().await;
    let dir = seed();
    seed_global_playbook(cfg.path(), "dup", GLOBAL_DUP);
    let vdir = dir.path().join(".apb/playbooks/dup/1.0.0");
    fs::create_dir_all(&vdir).unwrap();
    fs::write(
        vdir.join("playbook.yaml"),
        r#"
schema: 2
id: dup
name: Project Dup
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: done }
"#,
    )
    .unwrap();
    fs::write(dir.path().join(".apb/playbooks/dup/current"), "1.0.0").unwrap();

    let (status, json) = get_json(
        build_router(AppState::new(dir.path().to_path_buf())),
        "/api/playbooks/dup?scope=global",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["playbook"]["name"], "Global Dup");
    let (status, json) = get_json(
        build_router(AppState::new(dir.path().to_path_buf())),
        "/api/playbooks/dup",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["playbook"]["name"], "Project Dup");
    assert_eq!(json["scope"], "project");
}

/// `GET /api/playbooks/<id>/versions?scope=global` lists the global
/// store's versions, needs no workspace, and never answers the project's
/// versions of the same id; an id only the project holds is 404 there.
#[tokio::test]
async fn the_global_versions_are_the_global_store_s() {
    let cfg = crate::common::config_sandbox().await;
    let dir = seed();
    seed_global_playbook(cfg.path(), "dup", GLOBAL_DUP);
    let (status, json) = get_json(
        build_router(AppState::new_global()),
        "/api/playbooks/dup/versions?scope=global",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let versions: Vec<&str> = json
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["version"].as_str().unwrap())
        .collect();
    assert_eq!(versions, ["1.0.0"]);
    assert_eq!(json[0]["is_current"], true);
    let (status, _) = get_json(
        build_router(AppState::new(dir.path().to_path_buf())),
        "/api/playbooks/implement-task/versions?scope=global",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get_json(
        build_router(AppState::new(dir.path().to_path_buf())),
        "/api/playbooks/implement-task/versions?scope=team",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// An unknown scope answers 400 on the detail and on the fit.
#[tokio::test]
async fn an_unknown_scope_is_400() {
    let dir = seed();
    let (status, _) = get_json(
        build_router(AppState::new(dir.path().to_path_buf())),
        "/api/playbooks/implement-task?scope=team",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = get_json(
        build_router(AppState::new(dir.path().to_path_buf())),
        "/api/playbooks/implement-task/fit?scope=team",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// A global detail for an id only the project holds is 404.
#[tokio::test]
async fn a_missing_global_playbook_is_404() {
    let _cfg = crate::common::config_sandbox().await;
    let dir = seed();
    let app = build_router(AppState::new(dir.path().to_path_buf()));
    let (status, _) = get_json(app, "/api/playbooks/implement-task?scope=global").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
