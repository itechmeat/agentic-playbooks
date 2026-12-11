//! Internal crate of the `apb` command, published only so that
//! `cargo install agentic-playbooks` can build it. It is not a public API:
//! any item may change or disappear in any release, patch releases
//! included. Do not depend on it; use the `apb` command or its MCP server.

// The `testing` feature compiles test seams (shipped content of a test's
// own, a read-only child process, the billing defaults of the test suites)
// that no person's apb may carry. Cargo turns it on through the
// dev-dependencies whenever a test target is built, also next to an
// optimized binary (`cargo build --release --all-targets`), so it is
// refused outright in any build without debug assertions: a release or
// dist binary can never hold a seam, whatever else was built with it.
#[cfg(all(feature = "testing", not(debug_assertions)))]
compile_error!(
    "the apb-core `testing` feature is for test builds only and is refused in a build without debug assertions (a release or dist profile)"
);

// Unit tests run with an isolated global config dir, set before any test
// thread starts (`apb_core::config::test_isolation`).
#[cfg(test)]
crate::isolate_test_config!(std::env::temp_dir());

pub mod agent_actions;
pub mod agent_catalog;
pub mod agent_output;
pub mod agents;
pub mod baseline;
pub mod billing;
pub mod budget;
pub mod bundle;
pub mod bundled;
pub mod cache;
pub mod candidate;
pub mod candidate_pointer;
pub mod clock;
pub mod cloud_models;
pub mod concurrency;
pub mod config;
pub mod connector;
pub mod content;
pub mod corrections;
pub mod decision_probe;
pub mod decision_thresholds;
pub mod decisions;
pub mod demo;
pub mod detect;
pub mod diagram;
pub mod discover;
pub mod dismiss;
pub mod doctor;
pub mod duration;
pub mod edge_address;
pub mod effects;
// --- 0.24.0 eval suites ---
pub mod eval;
pub mod eval_doubles;
// --- end 0.24.0 eval suites ---
// host execution mode (0.23.0)
pub mod execution;
pub mod fingerprint;
pub mod follow_up;
pub mod fork;
pub mod fsutil;
pub mod git;
pub mod graphutil;
pub mod health;
// inbox waits (2026-11-20)
pub mod inbox_wait;
pub mod isolation;
pub mod judge;
pub mod judge_example;
pub mod known_problems;
pub mod launch;
pub mod list;
pub mod loop_items;
pub mod migration;
pub mod model_check;
pub mod models_table;
pub mod notify;
pub mod output_contract;
pub mod output_limits;
pub mod overrides;
pub mod param_pattern;
pub mod passkey;
pub mod policy_file;
pub mod preflight;
pub mod previous_success;
pub mod probation;
pub mod process_env;
pub mod process_mode;
pub mod profile;
pub mod profile_store;
pub mod project_checks;
pub mod projects;
pub mod publish;
pub mod quality;
pub mod readiness;
pub mod records;
pub mod registry;
pub mod rejection;
pub mod result_store;
pub mod review_form;
pub mod run_memory;
pub mod run_notes;
pub mod run_origin;
pub mod run_outputs;
pub mod run_params;
pub mod run_search;
pub mod save_nudge;
pub mod scenario;
pub mod schema;
pub mod schema_migrate;
pub mod scope;
pub mod scope_move;
pub mod scrub;
pub mod secret;
pub mod server_auth;
pub mod signed_store;
pub mod skill_description;
pub mod skill_rank;
pub mod skills;
pub mod start_key;
pub mod stats;
pub mod step_env;
pub mod store;
pub mod template;
pub mod templates;
pub mod text;
pub mod token_shape;
pub(crate) mod tree_install;
pub mod trigger;
pub mod trust;
pub mod unattended_policy;
pub mod untrusted;
pub mod url_component;
pub mod validate;
pub mod versioning;
pub mod workspace;
pub mod write_scope;
// The zcode agent module, at the path its callers have always used.
pub use agents::zcode;
pub mod zcode_tasks_index;

/// Shared lock for unit tests that touch process-global env
/// (`APB_CONFIG_DIR` etc.): tests within one crate run on parallel threads of
/// the same process, so env mutation needs to be serialized. Poisoning is
/// ignored - the lock only guards against a race on env, not a data invariant.
#[cfg(test)]
pub(crate) fn env_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// A config dir of a unit test's own: `APB_CONFIG_DIR` points at a fresh
/// directory under [`env_test_lock`] until drop, so a test that writes
/// launch floors, trust or the projects registry never touches the
/// developer's real config dir.
#[cfg(test)]
pub(crate) struct TestConfig {
    _dir: tempfile::TempDir,
    prev: Option<std::ffi::OsString>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
pub(crate) fn test_config() -> TestConfig {
    let lock = env_test_lock();
    let dir = tempfile::tempdir().unwrap();
    let prev = std::env::var_os("APB_CONFIG_DIR");
    // SAFETY: env mutation is serialized by the lock, held until drop.
    unsafe { std::env::set_var("APB_CONFIG_DIR", dir.path()) };
    TestConfig {
        _dir: dir,
        prev,
        _lock: lock,
    }
}

#[cfg(test)]
impl Drop for TestConfig {
    fn drop(&mut self) {
        // SAFETY: still under the lock (the guard drops after this body).
        unsafe {
            match &self.prev {
                Some(v) => std::env::set_var("APB_CONFIG_DIR", v),
                None => std::env::remove_var("APB_CONFIG_DIR"),
            }
        }
    }
}

/// Calls `call` again while it fails with an error `busy` accepts, for a
/// test whose threads contend on a [`fsutil::lock_dir`] lock: the lock is
/// not fair and gives up after about two seconds with "try again", so on a
/// slow machine a waiter may lose every round to a holder that re-takes it.
/// The test does what that answer asks, a few milliseconds apart. The guard
/// of [`RETRY_BUSY_FOR`] stays well below the lock's stale limit, so a lock
/// that is never released fails the test instead of being stolen.
#[cfg(test)]
pub(crate) fn retry_while_busy<T, E: std::fmt::Debug>(
    mut call: impl FnMut() -> Result<T, E>,
    busy: impl Fn(&E) -> bool,
) -> T {
    let deadline = std::time::Instant::now() + RETRY_BUSY_FOR;
    loop {
        match call() {
            Ok(v) => return v,
            Err(e) if busy(&e) && std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(e) => panic!("{e:?}"),
        }
    }
}

/// How long [`retry_while_busy`] keeps trying: half the lock's stale limit.
#[cfg(test)]
pub(crate) const RETRY_BUSY_FOR: std::time::Duration = std::time::Duration::from_secs(30);

/// Whether `e` is the answer of a lock held by a live owner, the one a
/// [`retry_while_busy`] caller retries: its kind and its text both.
#[cfg(test)]
pub(crate) fn io_lock_busy(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::WouldBlock && text_lock_busy(&e.to_string())
}

/// [`io_lock_busy`] for a store that carries the lock's error as text.
#[cfg(test)]
pub(crate) fn text_lock_busy(msg: &str) -> bool {
    msg.ends_with("is held by a live owner; try again")
}
