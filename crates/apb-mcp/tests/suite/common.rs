//! Shared test-only utilities for the consolidated apb-mcp integration
//! binary (see `../main.rs`).
//!
//! Nine of the fourteen former `tests/*.rs` files mutate process-wide env
//! vars (`APB_CONFIG_DIR`, `HOME`, `APB_AGENT_CMD`, `PATH`) to isolate
//! trust-store/config state, and each originally defined its own private
//! `static ENV_LOCK` on the assumption that it ran in its own cargo test
//! process (one file = one binary, so a lock only had to guard tests
//! *within* that file). Consolidating every `tests/*.rs` file into modules
//! of one binary means all their test functions now run as threads in the
//! same process, so separate per-file locks no longer prevent races
//! *between* modules - e.g. one module's test could overwrite
//! `APB_CONFIG_DIR` mid-run of another module's test. Every env-mutating
//! test across all modules must take this ONE shared lock instead.
//!
//! This uses `std::sync::Mutex` rather than `tokio::sync::Mutex` (contrast
//! apb-server's `common.rs`, which uses a tokio mutex): every env-mutating
//! test in this crate is a plain `#[test]` - none are `#[tokio::test]` and
//! none hold the guard across an `.await` - so the crate's existing
//! sync-mutex idiom (poison-tolerant via `unwrap_or_else(|e| e.into_inner())`)
//! is the minimal correct choice; pulling in a tokio runtime here would add
//! nothing.

use std::sync::{Mutex, MutexGuard};

pub static ENV_LOCK: Mutex<()> = Mutex::new(());

pub fn env_lock() -> MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// A private global config dir (`APB_CONFIG_DIR`) for one test, holding
/// [`ENV_LOCK`] for its lifetime and restoring the previous value on drop.
/// Any test that writes global state - a playbook save approves the saved
/// digest in `trust.json` - must hold one, or the write lands in the
/// developer's real `~/.config/apb`.
pub struct ConfigSandbox {
    _dir: tempfile::TempDir,
    prev: Vec<(&'static str, Option<std::ffi::OsString>)>,
    _lock: MutexGuard<'static, ()>,
}

pub fn config_sandbox() -> ConfigSandbox {
    sandbox(&[])
}

impl ConfigSandbox {
    /// The sandboxed config dir.
    pub fn path(&self) -> &std::path::Path {
        self._dir.path()
    }
}

/// A [`config_sandbox`] in which project registration works even on CI:
/// `CI` and `APB_NO_REGISTRY` are cleared for the test and restored on drop.
pub fn registry_sandbox() -> ConfigSandbox {
    sandbox(&["CI", "APB_NO_REGISTRY"])
}

/// A [`config_sandbox`] that is the default config dir too (a test build's
/// `APB_TEST_DEFAULT_CONFIG_DIR`), so it is not a redirected config dir:
/// its own `policy.yaml` decides the settings an agent channel holds to the
/// default dir's under a redirect (`trust.agent_script_approval`).
pub fn default_config_sandbox() -> ConfigSandbox {
    let sandbox = sandbox(&["APB_TEST_DEFAULT_CONFIG_DIR"]);
    // SAFETY: under ENV_LOCK, which the sandbox holds until drop.
    unsafe { std::env::set_var("APB_TEST_DEFAULT_CONFIG_DIR", sandbox.path()) };
    sandbox
}

fn sandbox(cleared: &[&'static str]) -> ConfigSandbox {
    let lock = env_lock();
    let dir = tempfile::tempdir().unwrap();
    let prev = std::iter::once("APB_CONFIG_DIR")
        .chain(cleared.iter().copied())
        .map(|name| (name, std::env::var_os(name)))
        .collect();
    // SAFETY: env mutation is serialized by ENV_LOCK, held until drop.
    unsafe {
        std::env::set_var("APB_CONFIG_DIR", dir.path());
        for name in cleared {
            std::env::remove_var(name);
        }
    }
    ConfigSandbox {
        _dir: dir,
        prev,
        _lock: lock,
    }
}

impl Drop for ConfigSandbox {
    fn drop(&mut self) {
        // SAFETY: still under ENV_LOCK (the guard drops after this body).
        unsafe {
            for (name, value) in &self.prev {
                match value {
                    Some(v) => std::env::set_var(name, v),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}
